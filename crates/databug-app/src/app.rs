#[path = "demo.rs"]
mod demo;

use crate::compare::{CompareAction, CompareView, Phase};
use crate::csv_import::{CsvImport, ImportOutcome};
use crate::dialogs::{ConnDialog, DialogOutcome};
use crate::er::{ErAction, ErView};
use crate::explorer::{Action, CatalogView, DbList, ExplorerCtx, ExplorerState};
use crate::icons::Logos;
use crate::assembly_dialog::{AssemblyDialog, AssemblyOutcome};
use crate::drop_dialog::{DropDialog, DropOutcome, DropTarget};
use crate::restore::{RestoreDialog, RestoreOutcome};
use crate::rename_dialog::{RenameDialog, RenameOutcome};
use crate::table_editor::{EditorOutcome, TableEditor};
use crate::editor::Editor;
use crate::grid::{fmt_duration, group, EditTarget, GridAction, ResultView};
use crate::params_dialog::{ParamsDialog, ParamsOutcome};
use crate::plan_view::PlanView;
use crate::session::{Cmd, Ev, EvSender, Session, SessionId};
use crate::store::{HistoryEntry, Project, SavedEditor, Settings, Store};
use crate::theme::{self, bold, connection_color, Palette, ThemeKind};
use eframe::egui::{self, Color32, CornerRadius, FontId, Key, KeyboardShortcut, Margin, Modifiers, RichText, Sense, Stroke};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use databug_core::{Capabilities, Catalog, ConnectionConfig, DbKind, DbObject, Dialect, ObjectKind, QueryEvent, TableInfo};
use databug_drivers::{ExecOptions, SourceRef};
use databug_sql::rename::{rename_references, target_at, RenameTarget};
use databug_sql::{changes_schema, classify, dangers, name_at, single_table_source, split_batches, split_statements, statement_at, statement_parts, StatementKind};

const META_BIT: u64 = 1 << 62;

#[derive(Clone, PartialEq)]
enum ConnState {
    Idle,
    Connecting,
    Connected,
    Failed(String),
}

#[derive(Clone, Copy, PartialEq)]
enum BottomTab {
    Output,
    Result(usize),
    Plan,
    History,
}

#[derive(Clone, Copy, PartialEq)]
enum LogKind {
    Info,
    Ok,
    Warn,
    Error,
}

struct LogLine {
    at: String,
    kind: LogKind,
    text: String,
    sql: Option<String>,
}

/// One line of the Output tab as plain text, for copying.
fn log_line_text(l: &LogLine) -> String {
    match &l.sql {
        Some(sql) => format!("{}  {}  {}", l.at, l.text, sql),
        None => format!("{}  {}", l.at, l.text),
    }
}

struct Running {
    job: u64,
    started: Instant,
    stmts: Vec<(String, Range<usize>)>,
    done: usize,
    explain: bool,
    analyze: bool,
    edit_refresh: Option<usize>,
    had_error: bool,
    /// reload the connection's schema when the job succeeds (DDL ran)
    refresh_after: bool,
    /// the query may have changed the schema: reload it when the job ends
    changes_schema: bool,
    done_toast: Option<String>,
    /// result views created for this job (by statement index)
    result_for_stmt: HashMap<usize, usize>,
}

enum TabFileAction {
    Open,
    Save(usize),
    SaveAs(usize),
}

struct Tab {
    id: u64,
    conn_id: String,
    title: String,
    editor: Editor,
    results: Vec<ResultView>,
    bottom: BottomTab,
    output: Vec<LogLine>,
    plan: Option<PlanView>,
    running: Option<Running>,
    manual_tx: bool,
    in_tx: bool,
    session: Option<Session>,
    state: ConnState,
    caps: Capabilities,
    tool: Option<Tool>,
    /// (reload schema, toast) applied to the next job dispatched in this tab
    after_job: Option<(bool, Option<String>)>,
    /// Id of this console's saved copy (stable across restarts) and the
    /// editor version last copied into it (0 forces a copy).
    doc: u64,
    synced: u64,
    /// Local `.sql` file backing this tab, if opened or saved to disk.
    file_path: Option<std::path::PathBuf>,
    /// Editor version when `file_path` was last loaded or saved.
    saved_version: Option<u64>,
    /// Last entered query parameter values for this tab.
    param_values: HashMap<String, String>,
    /// The last failed statement, for Claude to fix.
    fix: Option<crate::ai::Fix>,
}

impl Tab {
    fn is_dirty(&self) -> bool {
        self.file_path.is_some() && self.saved_version != Some(self.editor.version())
    }
}

struct CatalogEntry {
    catalog: Catalog,
    generation: u64,
    loading: bool,
    error: Option<String>,
}

/// A full-area tool shown in a tab instead of a console.
enum Tool {
    Er(ErView),
    Compare(Box<CompareView>),
    Roles(Box<crate::roles_view::RolesView>),
}

/// Object definitions that arrived from a metadata session, by request id.
/// What to do with an attachment once it's downloaded.
struct AttachmentReq {
    tab_id: u64,
    result: usize,
    name: String,
    doc_id: String,
    purpose: crate::docview::Purpose,
}

type SourcesDone = Vec<(u64, Vec<(SourceRef, Result<String, String>)>)>;

/// Why a batch of object definitions was requested.
enum SourcePurpose {
    Edit { conn_id: String },
    Compare { tab_id: u64, side: u8 },
    Rename { conn_id: String, schema: String, target: RenameTarget, new_name: String, script: String },
    /// Definitions fetched for "Find in database".
    Search { conn_id: String, schema: String, generation: u64 },
}

/// Messages from the update checker / installer threads.
enum UpdateMsg {
    Checked { result: Result<Option<crate::update::Release>, String>, manual: bool },
    /// What's happening, and how far the download is (0 to 1) while it runs.
    Progress(String, Option<f32>),
    Finished(Result<(), String>),
}

/// "A new version is available" state.
struct Updates {
    tx: mpsc::Sender<UpdateMsg>,
    rx: mpsc::Receiver<UpdateMsg>,
    checking: bool,
    available: Option<crate::update::Release>,
    window: bool,
    /// What the installer is doing right now.
    busy: Option<String>,
    /// The download's progress (0 to 1), for the progress bar.
    busy_frac: Option<f32>,
    error: Option<String>,
}

/// One result of "Find in database".
struct Hit {
    conn_id: String,
    schema: String,
    /// What matched: a relation or object kind; `None` for a column.
    kind: Option<ObjectKind>,
    name: String,
    /// Table of a column; the object for a definition match.
    table: Option<String>,
    /// Text around the match (definition hits) or the column type.
    context: String,
    object: Option<DbObject>,
    in_definition: bool,
}

/// "Find in database": object names, columns, definitions of views and
/// routines, and (as a generated query) table data.
struct DbSearch {
    query: String,
    all_connections: bool,
    conn_id: String,
    names: bool,
    columns: bool,
    definitions: bool,
    case: bool,
    hits: Vec<Hit>,
    pending: HashSet<u64>,
    generation: u64,
    searched: bool,
    focus: bool,
    filter_kind: Option<u8>,
}

struct Confirm {
    tab_id: u64,
    title: String,
    reasons: Vec<String>,
    stmts: Vec<(String, Range<usize>)>,
    explain: Option<bool>,
    edit_refresh: Option<usize>,
}

struct Toast {
    text: String,
    until: Instant,
}

/// Steps for `--screenshot`: open the sample database, run a query, show completion.
struct ScreenshotPlan {
    path: std::path::PathBuf,
    step: u32,
    wait_frames: u32,
    /// main (completion), light, plan, dialog
    scene: String,
}

pub struct DataBugApp {
    rt: tokio::runtime::Runtime,
    store: Store,
    settings: Settings,
    connections: Vec<ConnectionConfig>,
    catalogs: HashMap<String, CatalogEntry>,
    refreshed: HashSet<String>,
    meta: HashMap<String, Session>,
    tabs: Vec<Tab>,
    active: usize,
    tx: EvSender,
    rx: mpsc::Receiver<(SessionId, Ev)>,
    next_id: u64,
    history: Vec<HistoryEntry>,
    history_filter: String,
    explorer: ExplorerState,
    logos: Logos,
    table_editor: Option<TableEditor>,
    csv: Option<CsvImport>,
    rename: Option<RenameDialog>,
    /// The explorer's Drop… confirmation.
    drop: Option<DropDialog>,
    restore: Option<RestoreDialog>,
    aws_add: Option<crate::aws_discovery::AwsDiscovery>,
    /// SQL Server: New assembly, or an assembly's Properties.
    assembly: Option<AssemblyDialog>,
    params: Option<ParamsDialog>,
    ask: Option<crate::ai::AskDialog>,
    pending_sources: HashMap<u64, SourcePurpose>,
    dialog: Option<ConnDialog>,
    editing_conn: Option<String>,
    confirm: Option<Confirm>,
    /// The connection whose query consoles Delete all… is asking about.
    console_delete: Option<String>,
    toasts: Vec<Toast>,
    screenshot: Option<ScreenshotPlan>,
    mem: (Instant, Option<u64>),
    applied_zoom: Option<f32>,
    applied_theme: Option<(u64, bool, f32)>,
    /// The interface and editor fonts last installed.
    applied_fonts: Option<(String, String)>,
    /// Fonts installed on this computer, listed in the background the
    /// first time the font settings show.
    system_fonts: Option<std::sync::Arc<std::sync::OnceLock<Vec<theme::SystemFont>>>>,
    /// The editor font list shows every font, not just monospaced ones.
    all_code_fonts: bool,
    ctx: egui::Context,
    /// Configs for the extra databases picked on a connection (`id@db`).
    virtuals: Vec<ConnectionConfig>,
    /// Databases listed per connection's server.
    databases: HashMap<String, DbList>,
    /// Connections the user disconnected (kept in the list).
    disconnected: HashSet<String>,
    /// The connection button was clicked while signed out: open its menu
    /// once this connection is signed in.
    menu_after_connect: Option<String>,
    /// The scripted video tour (`DATABUG_SHOT_SCENE=demo`).
    demo: Option<demo::Demo>,
    /// After an edit in the document view: select this document (tab, `_id`)
    /// in the next document result of that tab.
    doc_reselect: Option<(u64, String)>,
    /// Attachment downloads in flight, by request id.
    attachment_reqs: HashMap<u64, AttachmentReq>,
    attachments_done: Vec<(u64, Result<Vec<u8>, String>)>,
    /// Connections whose last sign-in failed, with the error. Nothing
    /// connects to them automatically until the user retries, so a wrong
    /// password can't lock the account with repeated attempts.
    failed: HashMap<String, String>,
    /// Extra databases to reload once their connection signs in again.
    pending_virtual_refresh: HashSet<String>,
    /// What each metadata session last reported (connecting, connected, …).
    meta_state: HashMap<String, ConnState>,
    projects: Vec<Project>,
    theme_editor: bool,
    /// Screenshots: a top bar menu to hold open ("settings", "theme").
    shot_menu: Option<&'static str>,
    theme_dirty: bool,
    pending_search: Option<String>,
    db_search: Option<DbSearch>,
    updates: Updates,
    frame_stats: Option<FrameStats>,
    /// Consoles' text, open or closed, so closed ones can be reopened.
    editors: Vec<SavedEditor>,
    /// When `editors` first changed since it was last written to disk.
    editors_dirty: Option<Instant>,
    /// Off for screenshots, which must not touch the user's saved consoles.
    persist_editors: bool,
    /// Consoles closed in this run, most recent last, for Ctrl/⌘ + Shift + T.
    /// Closing removes a console from the saved list; this keeps it in memory only.
    closed_stack: Vec<SavedEditor>,
    /// A saved console to reopen at the end of the frame.
    reopen_request: Option<u64>,
}

fn now_hms() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let local = secs % 86_400;
    format!("{:02}:{:02}:{:02}", local / 3600, (local / 60) % 60, local % 60)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn ago(secs: u64) -> String {
    let d = now_secs().saturating_sub(secs);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86_399 => format!("{} h ago", d / 3600),
        _ => format!("{} d ago", d / 86_400),
    }
}

fn rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: u64 = s.split_whitespace().nth(1)?.parse().ok()?;
        Some(pages * 4096)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn one_line(sql: &str, max: usize) -> String {
    let s: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > max {
        s.chars().take(max).collect::<String>() + "…"
    } else {
        s
    }
}

pub fn select_top(dialect: Dialect, schema: &str, table: &str, default_schema: &str) -> String {
    let q = |s: &str| dialect.quote_ident(s);
    let name = if schema.is_empty() || schema.eq_ignore_ascii_case(default_schema) { q(table) } else { format!("{}.{}", q(schema), q(table)) };
    match dialect {
        Dialect::MsSql => format!("SELECT TOP 100 * FROM {name};"),
        Dialect::Mongo => format!("db.{table}.find({{}}).limit(100)"),
        _ => format!("SELECT * FROM {name} LIMIT 100;"),
    }
}

/// A Redis argument, quoted when it has spaces, quotes or is empty.
pub fn redis_arg(s: &str) -> String {
    if !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c == '"' || c == '\'' || c == '\\') {
        return s.to_string();
    }
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"))
}

/// The command that shows a Redis key's value, by its type.
pub fn redis_view(key: &str, ty: &str) -> String {
    let k = redis_arg(key);
    match ty {
        "string" => format!("GET {k}"),
        "hash" => format!("HGETALL {k}"),
        "list" => format!("LRANGE {k} 0 99"),
        "set" => format!("SMEMBERS {k}"),
        "zset" => format!("ZRANGE {k} 0 99 WITHSCORES"),
        "stream" => format!("XRANGE {k} - + COUNT 100"),
        "ReJSON-RL" => format!("JSON.GET {k}"),
        _ => format!("TYPE {k}"),
    }
}

pub fn ddl(dialect: Dialect, schema: &str, t: &TableInfo) -> String {
    if dialect == Dialect::Redis {
        let ty = t.columns.first().map(|c| c.data_type.as_str()).unwrap_or("");
        let ttl = t.columns.get(1).map(|c| c.data_type.as_str()).unwrap_or("");
        let k = redis_arg(&t.name);
        return format!("# {} · {ty} · {ttl}\n{}\nTTL {k}\nMEMORY USAGE {k}\nOBJECT ENCODING {k}", t.name, redis_view(&t.name, ty));
    }
    if dialect == Dialect::Mongo {
        let fields: Vec<String> = t.columns.iter().map(|c| format!("//   {}: {}", c.name, c.data_type)).collect();
        return format!("// Collection {} — fields seen in a sample of documents:\n{}\ndb.{}.find({{}}).limit(20)", t.name, fields.join("\n"), t.name);
    }
    if dialect == Dialect::Athena {
        let q = |s: &str| dialect.quote_ident(s);
        let cols: Vec<String> = t.columns.iter().map(|c| format!("--   {} {}", c.name, c.data_type)).collect();
        let parts = t.indexes.iter().find(|i| i.name == "partitions").map(|i| format!("-- Partitioned by {}: filter on it to scan less\n", i.columns.join(", "))).unwrap_or_default();
        let what = if t.kind == databug_core::ObjectKind::View { "VIEW" } else { "TABLE" };
        return format!("-- {} {}.{}\n{}\n{parts}SHOW CREATE {what} {}.{}", what.to_lowercase(), schema, t.name, cols.join("\n"), q(schema), q(&t.name));
    }
    if dialect == Dialect::PartiQl {
        let q = |s: &str| dialect.quote_ident(s);
        let mut out = format!("-- DynamoDB table {} · {} attributes seen\n-- Keys and indexes (filter on a partition key with = or IN, or the query reads the whole table):\n", t.name, t.columns.len());
        for i in &t.indexes {
            out.push_str(&format!("--   {} · {}\n", if i.primary { "table" } else { &i.name }, i.detail));
        }
        let ix = t.indexes.iter().find(|i| i.primary);
        let (from, pk) = (q(&t.name), ix.and_then(|i| i.columns.first()).map(|c| q(c)).unwrap_or_else(|| "pk".into()));
        out.push_str(&format!("SELECT * FROM {from} WHERE {pk} = ?"));
        return out;
    }
    databug_sql::ddl::script(dialect, &databug_sql::ddl::create_table(dialect, schema, t))
}

/// Whether DataBug draws its own title bar (Linux; `DATABUG_CUSTOM_FRAME=1`
/// elsewhere to try it): drag the toolbar to move, double-click to maximize,
/// its own minimize / maximize / close buttons, and edges to resize.
/// DataBug draws the title bar itself (with its own minimize, maximize and
/// close buttons) on Windows and Linux, so the top bar is the title bar.
pub fn custom_window_frame() -> bool {
    cfg!(any(target_os = "linux", windows)) || std::env::var_os("DATABUG_CUSTOM_FRAME").is_some()
}

/// Whether DataBug rounds the window's corners itself: the window is
/// transparent and the title and status bars have rounded outer corners.
/// Windows 11 rounds them natively (`round_window_corners`) and macOS
/// windows are rounded already.
pub fn painted_corners() -> bool {
    custom_window_frame() && !cfg!(windows)
}

/// Radius of the window's outer corners (like Chrome's).
const WINDOW_RADIUS: u8 = 10;

/// Windows 11: ask the system to round DataBug's frameless window, with
/// the same corners and shadow as other windows. Older Windows ignores it.
#[cfg(windows)]
pub fn round_window_corners(cc: &eframe::CreationContext<'_>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
    let Ok(handle) = cc.window_handle() else { return };
    if let RawWindowHandle::Win32(w) = handle.as_raw() {
        let pref = DWMWCP_ROUND;
        // SAFETY: a valid window handle and a pointer to an i32 that lives
        // for the call, as the attribute expects
        unsafe {
            DwmSetWindowAttribute(w.hwnd.get() as windows_sys::Win32::Foundation::HWND, DWMWA_WINDOW_CORNER_PREFERENCE as u32, (&pref as *const i32).cast(), std::mem::size_of::<i32>() as u32);
        }
    }
}

/// macOS: the top bar extends into the title bar, next to the window's own
/// close, minimize and zoom buttons (see `main.rs`).
pub fn mac_title_bar() -> bool {
    cfg!(target_os = "macos") && std::env::var_os("DATABUG_CUSTOM_FRAME").is_none()
}

/// Height of the top bar, which is also the window's title bar.
pub fn top_bar_height() -> f32 {
    if mac_title_bar() {
        32.0
    } else {
        40.0
    }
}

/// Minimize, maximize and close, drawn like the rest of the app.
fn window_buttons(ui: &mut egui::Ui, p: &Palette, ctx: &egui::Context) {
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    let button = |ui: &mut egui::Ui, hover_fill: Color32, tip: &str| -> (egui::Response, egui::Rect, Color32) {
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(34.0, 28.0), Sense::click());
        if resp.hovered() {
            ui.painter().rect_filled(rect, CornerRadius::same(6), hover_fill);
        }
        let color = if resp.hovered() && hover_fill != p.hover { Color32::WHITE } else if resp.hovered() { p.text } else { p.muted };
        (resp.on_hover_text(tip), rect, color)
    };
    // right to left: close, maximize, minimize
    let (close, r, c) = button(ui, Color32::from_rgb(0xc4, 0x2b, 0x1c), "Close");
    let k = 5.0;
    let st = Stroke::new(1.4_f32, c);
    ui.painter().line_segment([r.center() + egui::vec2(-k, -k), r.center() + egui::vec2(k, k)], st);
    ui.painter().line_segment([r.center() + egui::vec2(-k, k), r.center() + egui::vec2(k, -k)], st);
    let (max, r, c) = button(ui, p.hover, if maximized { "Restore" } else { "Maximize" });
    let st = Stroke::new(1.3_f32, c);
    if maximized {
        let back = egui::Rect::from_center_size(r.center() + egui::vec2(1.5, -1.5), egui::vec2(8.0, 8.0));
        let front = egui::Rect::from_center_size(r.center() + egui::vec2(-1.5, 1.5), egui::vec2(8.0, 8.0));
        ui.painter().line_segment([back.left_top(), back.right_top()], st);
        ui.painter().line_segment([back.right_top(), back.right_bottom()], st);
        ui.painter().rect_stroke(front, CornerRadius::same(1), st, egui::StrokeKind::Middle);
    } else {
        ui.painter().rect_stroke(egui::Rect::from_center_size(r.center(), egui::vec2(10.0, 10.0)), CornerRadius::same(1), st, egui::StrokeKind::Middle);
    }
    let (min, r, c) = button(ui, p.hover, "Minimize");
    ui.painter().line_segment([r.center() + egui::vec2(-5.0, 0.0), r.center() + egui::vec2(5.0, 0.0)], Stroke::new(1.4_f32, c));
    if close.clicked() {
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
    if max.clicked() {
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
    }
    if min.clicked() {
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    }
}

/// Resize an undecorated window from its edges and corners.
fn edge_resize(ctx: &egui::Context) {
    use egui::{CursorIcon, ResizeDirection as D};
    let (pos, pressed, maximized, rect) = ctx.input(|i| (i.pointer.hover_pos(), i.pointer.primary_pressed(), i.viewport().maximized.unwrap_or(false), i.screen_rect()));
    let Some(pos) = pos else { return };
    if maximized {
        return;
    }
    let m = 5.0;
    let (l, r, t, b) = (pos.x - rect.left() < m, rect.right() - pos.x < m, pos.y - rect.top() < m, rect.bottom() - pos.y < m);
    let dir = match (l, r, t, b) {
        (true, _, true, _) => Some((D::NorthWest, CursorIcon::ResizeNorthWest)),
        (_, true, true, _) => Some((D::NorthEast, CursorIcon::ResizeNorthEast)),
        (true, _, _, true) => Some((D::SouthWest, CursorIcon::ResizeSouthWest)),
        (_, true, _, true) => Some((D::SouthEast, CursorIcon::ResizeSouthEast)),
        (true, ..) => Some((D::West, CursorIcon::ResizeWest)),
        (_, true, ..) => Some((D::East, CursorIcon::ResizeEast)),
        (_, _, true, _) => Some((D::North, CursorIcon::ResizeNorth)),
        (.., true) => Some((D::South, CursorIcon::ResizeSouth)),
        _ => None,
    };
    if let Some((d, icon)) = dir {
        ctx.set_cursor_icon(icon);
        if pressed {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(d));
        }
    }
}

/// What the user picked in the toolbar's consoles list.
/// A console's database and schema choices (see `console_scope`).
struct ConsoleScope {
    base: String,
    dbs: Vec<(String, String)>,
    db_now: Option<String>,
    default: String,
    current: String,
    schemas: Vec<String>,
    pickable: bool,
}

/// A connection's entries in the Consoles panel.
struct ConsoleGroup {
    id: String,
    name: String,
    kind: DbKind,
    live: bool,
    rows: Vec<ConsoleRow>,
}

enum ConsoleRow {
    /// An open tab: a console, or a table / routine / tool opened from the connection.
    Open { tab: usize, tool: bool, active: bool, title: String, scope: String, detail: Option<(String, egui::Color32)> },
    /// A console that isn't open: from an earlier session, or a closed tab.
    Saved { id: u64, title: String, ago: String, preview: String },
}

/// The Consoles panel under the explorer, as DataGrip's Services: each
/// connection's open tabs (state, last run time) and saved consoles.
fn consoles_panel(ui: &mut egui::Ui, p: &Palette, logos: &crate::icons::Logos, groups: &[ConsoleGroup]) -> Option<ConsolePick> {
    let mut pick = None;
    ui.label(RichText::new("Query consoles").font(bold(13.0)));
    ui.add_space(4.0);
    if groups.is_empty() {
        ui.label(RichText::new("Open a query console from a connection's menu or with Ctrl/⌘ + T. Query consoles you keep show up here.").size(11.5).color(p.faint));
        return None;
    }
    let collapsed: HashSet<String> = ui.data(|d| d.get_temp(egui::Id::new("consoles-collapsed"))).unwrap_or_default();
    const ROW: f32 = 22.0;
    egui::ScrollArea::vertical().drag_to_scroll(false).auto_shrink([false, false]).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let row = |ui: &mut egui::Ui, depth: f32| {
            let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW), Sense::click());
            (rect, resp, rect.left() + 6.0 + depth * 16.0)
        };
        for g in groups {
            let folded = collapsed.contains(&g.id);
            let (rect, resp, x) = row(ui, 0.0);
            if resp.hovered() {
                ui.painter().rect_filled(rect, CornerRadius::same(5), p.hover);
            }
            crate::icons::paint_arrow(ui.painter(), egui::Rect::from_center_size(egui::pos2(x + 5.0, rect.center().y), egui::vec2(10.0, 10.0)), !folded, p.muted);
            logos.paint(ui, egui::Rect::from_center_size(egui::pos2(x + 21.0, rect.center().y), egui::vec2(14.0, 14.0)), g.kind);
            if g.live {
                ui.painter().circle_filled(egui::pos2(x + 28.5, rect.center().y + 5.0), 3.2, p.island);
                ui.painter().circle_filled(egui::pos2(x + 28.5, rect.center().y + 5.0), 2.3, p.success);
            }
            ui.painter().text(egui::pos2(x + 36.0, rect.center().y), egui::Align2::LEFT_CENTER, &g.name, FontId::proportional(12.8), p.text);
            if resp.clicked() {
                pick = Some(ConsolePick::Toggle(g.id.clone()));
            }
            // right-click a connection: close every tab open on it
            let open: Vec<usize> = g.rows.iter().filter_map(|r| if let ConsoleRow::Open { tab, .. } = r { Some(*tab) } else { None }).collect();
            resp.context_menu(|ui| {
                ui.set_min_width(200.0);
                let label = match open.len() {
                    0 => "Close all".to_string(),
                    1 => "Close 1 open tab".to_string(),
                    n => format!("Close all {n} open tabs"),
                };
                if ui.add_enabled(!open.is_empty(), egui::Button::new(label)).on_disabled_hover_text("Nothing is open on this connection").clicked() {
                    pick = Some(ConsolePick::Close(open.clone()));
                    ui.close_menu();
                }
                if ui.button(RichText::new("Delete all query consoles…").color(p.danger)).on_hover_text("Close this connection's tabs and delete its query consoles, open and closed").clicked() {
                    pick = Some(ConsolePick::DeleteAll(g.id.clone()));
                    ui.close_menu();
                }
            });
            if folded {
                continue;
            }
            for r in &g.rows {
                let (rect, resp, x) = row(ui, 1.0);
                let icon = egui::Rect::from_center_size(egui::pos2(x + 8.0, rect.center().y), egui::vec2(13.0, 13.0));
                match r {
                    ConsoleRow::Open { tab, tool, active, title, scope, detail } => {
                        if *active {
                            ui.painter().rect_filled(rect, CornerRadius::same(5), p.selection.gamma_multiply(0.6));
                        } else if resp.hovered() {
                            ui.painter().rect_filled(rect, CornerRadius::same(5), p.hover);
                        }
                        if *tool {
                            crate::icons::paint_kind(ui.painter(), icon, databug_core::ObjectKind::Table, p);
                        } else {
                            crate::icons::paint_console(ui.painter(), icon, p.accent);
                        }
                        let name = ui.painter().layout_no_wrap(title.clone(), FontId::proportional(12.8), p.text);
                        let name_w = name.size().x;
                        ui.painter().galley(egui::pos2(x + 20.0, rect.center().y - name.size().y / 2.0), name, p.text);
                        if let Some((text, color)) = detail {
                            let d = ui.painter().layout_no_wrap(text.clone(), FontId::proportional(11.5), *color);
                            let dx = (rect.right() - 8.0 - d.size().x).max(x + 26.0 + name_w);
                            ui.painter().galley(egui::pos2(dx, rect.center().y - d.size().y / 2.0), d, *color);
                        }
                        let resp = resp.on_hover_text(if scope.is_empty() { title.clone() } else { format!("{title} [{scope}]") });
                        if resp.clicked() {
                            pick = Some(ConsolePick::Activate(*tab));
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Close").clicked() {
                                pick = Some(ConsolePick::Close(vec![*tab]));
                                ui.close_menu();
                            }
                            if !*tool && ui.button(RichText::new("Delete").color(p.danger)).on_hover_text("Close it and remove it from the list").clicked() {
                                pick = Some(ConsolePick::DeleteOpen(*tab));
                                ui.close_menu();
                            }
                        });
                    }
                    ConsoleRow::Saved { id, title, ago, preview } => {
                        if resp.hovered() {
                            ui.painter().rect_filled(rect, CornerRadius::same(5), p.hover);
                        }
                        crate::icons::paint_console(ui.painter(), icon, p.faint);
                        ui.painter().text(egui::pos2(x + 20.0, rect.center().y), egui::Align2::LEFT_CENTER, title, FontId::proportional(12.8), p.muted);
                        let a = ui.painter().layout_no_wrap(ago.clone(), FontId::proportional(11.5), p.faint);
                        ui.painter().galley(egui::pos2(rect.right() - 8.0 - a.size().x, rect.center().y - a.size().y / 2.0), a, p.faint);
                        let resp = resp.on_hover_text(if preview.is_empty() { format!("{title} (closed)") } else { format!("{title} (closed)\n{preview}") });
                        if resp.clicked() {
                            pick = Some(ConsolePick::Open(*id));
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Open").clicked() {
                                pick = Some(ConsolePick::Open(*id));
                                ui.close_menu();
                            }
                            if ui.button(RichText::new("Delete").color(p.danger)).clicked() {
                                pick = Some(ConsolePick::Delete(*id));
                                ui.close_menu();
                            }
                        });
                    }
                }
            }
        }
    });
    pick
}

/// What was picked in the Consoles panel.
enum ConsolePick {
    /// Switch to an open tab.
    Activate(usize),
    /// Reopen a saved console.
    Open(u64),
    /// Delete a saved console.
    Delete(u64),
    /// Close these open tabs (a console, or all of a connection's).
    Close(Vec<usize>),
    /// Close an open console and delete it.
    DeleteOpen(usize),
    /// Ask, then close and delete all of a connection's consoles.
    DeleteAll(String),
    /// Collapse or expand a connection's group.
    Toggle(String),
}

/// Closed consoles kept for reopening; the oldest go first.
const MAX_SAVED_EDITORS: usize = 300;

const DEMO_SQL: &str = "-- Top customers by lifetime value\nSELECT c.name, c.city, COUNT(o.id) AS orders, SUM(o.total) AS lifetime_total\nFROM customers c\nJOIN orders o ON o.customer_id = c.id\nWHERE o.status = 'shipped'\nGROUP BY c.name, c.city\nORDER BY lifetime_total DESC\nLIMIT 200;\n";

impl DataBugApp {
    pub fn new(cc: &eframe::CreationContext<'_>, screenshot: Option<std::path::PathBuf>) -> Self {
        theme::install_fonts(&cc.egui_ctx, "", "");
        #[cfg(windows)]
        round_window_corners(cc);
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().thread_name("databug-io").build().expect("tokio runtime");
        let store = Store::open();
        let settings = store.load_settings();
        let connections = store.load_connections();
        let projects = store.load_projects();
        let history = store.load_history(2000);
        let persist_editors = screenshot.is_none();
        let editors = if persist_editors { store.load_editors() } else { Vec::new() };
        let (tx, rx) = mpsc::channel();
        let mut app = DataBugApp {
            rt,
            store,
            settings,
            connections,
            catalogs: HashMap::new(),
            refreshed: HashSet::new(),
            meta: HashMap::new(),
            tabs: Vec::new(),
            active: 0,
            tx,
            rx,
            next_id: 1,
            history,
            history_filter: String::new(),
            explorer: ExplorerState::default(),
            logos: Logos::default(),
            table_editor: None,
            csv: None,
            rename: None,
            drop: None,
            restore: None,
            aws_add: None,
            assembly: None,
            params: None,
            ask: None,
            pending_sources: HashMap::new(),
            dialog: None,
            editing_conn: None,
            confirm: None,
            console_delete: None,
            toasts: Vec::new(),
            demo: screenshot.as_ref().filter(|_| std::env::var("DATABUG_SHOT_SCENE").as_deref() == Ok("demo")).map(|dir| demo::Demo::new(dir.clone())),
            screenshot: screenshot.filter(|_| std::env::var("DATABUG_SHOT_SCENE").as_deref() != Ok("demo")).map(|path| ScreenshotPlan { path, step: 0, wait_frames: 0, scene: std::env::var("DATABUG_SHOT_SCENE").unwrap_or_else(|_| "main".into()) }),
            mem: (Instant::now() - Duration::from_secs(10), None),
            applied_theme: None,
            applied_fonts: None,
            system_fonts: None,
            all_code_fonts: false,
            applied_zoom: None,
            ctx: cc.egui_ctx.clone(),
            virtuals: Vec::new(),
            databases: HashMap::new(),
            disconnected: HashSet::new(),
            menu_after_connect: None,
            doc_reselect: None,
            attachment_reqs: HashMap::new(),
            attachments_done: Vec::new(),
            failed: HashMap::new(),
            pending_virtual_refresh: HashSet::new(),
            meta_state: HashMap::new(),
            projects,
            theme_editor: false,
            shot_menu: None,
            theme_dirty: false,
            pending_search: None,
            frame_stats: std::env::var_os("DATABUG_FRAME_STATS").map(|_| FrameStats::default()),
            updates: {
                let (tx, rx) = mpsc::channel();
                Updates { tx, rx, checking: false, available: None, window: false, busy: None, busy_frac: None, error: None }
            },
            db_search: None,
            editors,
            editors_dirty: None,
            persist_editors,
            closed_stack: Vec::new(),
            reopen_request: None,
        };
        if app.settings.current_project.as_ref().map(|id| !app.projects.iter().any(|p| &p.id == id)).unwrap_or(false) {
            app.settings.current_project = None;
        }
        app.rebuild_virtuals();
        // every connection starts disconnected (including right after an update);
        // expanding one in the explorer, or using it, connects
        if app.screenshot.is_none() && app.demo.is_none() {
            app.disconnected = app.connections.iter().map(|c| c.id.clone()).collect();
        }
        // look for a newer release: at startup (at most every 6 hours) and then once a day
        let testing = (app.screenshot.is_some() || app.demo.is_some()) && std::env::var_os("DATABUG_UPDATE_URL").is_none();
        if !testing {
            // only one version on disk: drop the downloads of earlier updates
            std::thread::spawn(|| {
                crate::update::remove_old_downloads();
                // worked out off the UI thread, before the update window needs it
                let _ = crate::update::install_kind();
            });
        }
        if app.settings.check_updates && !testing {
            if now_secs().saturating_sub(app.settings.last_update_check) > 6 * 3600 {
                app.check_updates(false);
            }
            let tx = app.updates.tx.clone();
            let ctx = cc.egui_ctx.clone();
            app.rt.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
                    let result = tokio::task::spawn_blocking(crate::update::check).await.unwrap_or_else(|e| Err(e.to_string()));
                    if tx.send(UpdateMsg::Checked { result, manual: false }).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            });
        }
        egui_extras::install_image_loaders(&cc.egui_ctx);
        app.logos = Logos::discover(&cc.egui_ctx);
        for c in app.connections.iter().chain(app.virtuals.iter()).cloned().collect::<Vec<_>>() {
            if let Some(cat) = app.store.load_catalog(&c.id) {
                app.catalogs.insert(c.id.clone(), CatalogEntry { catalog: cat, generation: 1, loading: false, error: None });
            }
        }
        app
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn toast(&mut self, text: impl Into<String>) {
        self.toasts.push(Toast { text: text.into(), until: Instant::now() + Duration::from_secs(4) });
    }

    /// A saved connection, or one of the extra databases picked on it (`id@db`).
    fn conn(&self, id: &str) -> Option<&ConnectionConfig> {
        self.connections.iter().find(|c| c.id == id).or_else(|| self.virtuals.iter().find(|c| c.id == id))
    }

    /// Regenerate the configs of the extra databases after connections change.
    fn rebuild_virtuals(&mut self) {
        self.virtuals = self
            .connections
            .iter()
            .filter(|c| c.supports_databases())
            .flat_map(|c| c.visible_databases.iter().flatten().map(move |d| c.for_database(d)))
            .collect();
    }

    /// Connections the explorer lists: the current project's, in its order.
    fn visible_connections(&self) -> Vec<ConnectionConfig> {
        match self.settings.current_project.as_ref().and_then(|id| self.projects.iter().find(|p| &p.id == id)) {
            Some(pr) => pr.connections.iter().filter_map(|id| self.connections.iter().find(|c| &c.id == id)).cloned().collect(),
            None => self.connections.clone(),
        }
    }

    fn palette(&self) -> Palette {
        theme::palette(self.settings.theme, &self.settings.overrides())
    }

    /// Close every session of a connection (and its extra databases).
    fn disconnect(&mut self, base: &str) {
        let mut rolled_back = false;
        for t in self.tabs.iter_mut().filter(|t| ConnectionConfig::base_id(&t.conn_id) == base) {
            if let Some(s) = t.session.take() {
                s.abort();
            }
            rolled_back |= t.in_tx;
            t.in_tx = false;
            t.state = ConnState::Idle;
            if t.running.take().is_some() {
                t.editor.running = None;
                t.output.push(LogLine { at: now_hms(), kind: LogKind::Warn, text: "Disconnected; the running statement was abandoned".into(), sql: None });
            }
        }
        self.meta.retain(|k, s| {
            let keep = ConnectionConfig::base_id(k) != base;
            if !keep {
                s.abort();
            }
            keep
        });
        self.meta_state.retain(|k, _| ConnectionConfig::base_id(k) != base);
        for (k, e) in self.catalogs.iter_mut() {
            if ConnectionConfig::base_id(k) == base {
                e.loading = false;
            }
        }
        self.refreshed.retain(|k| ConnectionConfig::base_id(k) != base);
        if rolled_back {
            self.toast("Open transactions were rolled back");
        }
    }

    /// The window is closing: sign out of every database (open transactions
    /// roll back on the server), giving the sessions a moment to close cleanly.
    fn disconnect_all(&mut self) {
        let bases: HashSet<String> = self.tabs.iter().filter(|t| t.session.is_some()).map(|t| ConnectionConfig::base_id(&t.conn_id).to_string()).chain(self.meta.keys().map(|k| ConnectionConfig::base_id(k).to_string())).collect();
        if bases.is_empty() {
            return;
        }
        for b in &bases {
            self.disconnect(b);
        }
        // the workers end once their channels close; let them drop their connections
        self.rt.block_on(async { tokio::time::sleep(Duration::from_millis(250)).await });
    }

    fn catalog(&self, conn_id: &str) -> Option<&Catalog> {
        self.catalogs.get(conn_id).map(|e| &e.catalog)
    }

    // ---------- sessions and catalogs ----------

    fn spawn_session(&self, id: SessionId, cfg: &ConnectionConfig, ctx: &egui::Context) -> Session {
        let pw = self.store.password(ConnectionConfig::base_id(&cfg.id));
        let ssh = cfg.ssh.as_ref().and_then(|_| self.store.password(&databug_core::SshTunnel::secret_id(&cfg.id)));
        Session::spawn(self.rt.handle(), id, cfg.clone(), pw, ssh, self.tx.clone(), ctx.clone())
    }

    fn refresh_catalog(&mut self, conn_id: &str, ctx: &egui::Context) {
        let Some(cfg) = self.conn(conn_id).cloned() else { return };
        if !self.meta.contains_key(conn_id) {
            let sid = META_BIT | self.id();
            let s = self.spawn_session(sid, &cfg, ctx);
            self.meta.insert(conn_id.to_string(), s);
        }
        self.meta[conn_id].send(Cmd::Introspect);
        if cfg.supports_databases() && !conn_id.contains('@') {
            self.meta[conn_id].send(Cmd::ListDatabases);
            let d = self.databases.entry(conn_id.to_string()).or_insert(DbList { names: Vec::new(), current: String::new(), loading: false, error: None });
            d.loading = true;
        }
        self.disconnected.remove(ConnectionConfig::base_id(conn_id));
        self.refreshed.insert(conn_id.to_string());
        let e = self.catalogs.entry(conn_id.to_string()).or_insert(CatalogEntry { catalog: Catalog::default(), generation: 0, loading: false, error: None });
        e.loading = true;
        e.error = None;
    }

    /// (connected, connecting) for a saved connection: whether any of its
    /// sessions is signed in right now, or is signing in.
    fn liveness(&self, base: &str) -> (bool, bool) {
        let mut live = false;
        let mut connecting = false;
        let states = self.meta_state.iter().filter(|(k, _)| ConnectionConfig::base_id(k) == base).map(|(_, s)| s).chain(self.tabs.iter().filter(|t| t.session.is_some() && ConnectionConfig::base_id(&t.conn_id) == base).map(|t| &t.state));
        for s in states {
            match s {
                ConnState::Connected => live = true,
                ConnState::Connecting => connecting = true,
                _ => {}
            }
        }
        if self.disconnected.contains(base) {
            return (false, false);
        }
        (live, connecting && !live)
    }

    fn is_failed(&self, conn_id: &str) -> bool {
        self.failed.contains_key(ConnectionConfig::base_id(conn_id))
    }

    /// The user asked to connect again: allow sign-in attempts.
    fn clear_failure(&mut self, conn_id: &str) {
        self.failed.remove(ConnectionConfig::base_id(conn_id));
    }

    fn ensure_catalog(&mut self, conn_id: &str, ctx: &egui::Context) {
        if !self.refreshed.contains(conn_id) && !self.is_failed(conn_id) {
            self.refresh_catalog(conn_id, ctx);
        }
    }

    // ---------- tabs ----------

    fn open_console(&mut self, conn_id: &str, text: Option<String>, ctx: &egui::Context) -> usize {
        let Some(cfg) = self.conn(conn_id).cloned() else { return self.active };
        let id = self.id();
        // query console, query console 2, …: the first name no open or saved console of
        // this connection uses (the tab's brackets say which database it is)
        let base = ConnectionConfig::base_id(conn_id);
        let taken: HashSet<String> = self
            .tabs
            .iter()
            .filter(|t| ConnectionConfig::base_id(&t.conn_id) == base)
            .map(|t| t.title.clone())
            .chain(self.editors.iter().filter(|e| ConnectionConfig::base_id(&e.conn_id) == base).map(|e| e.title.clone()))
            .collect();
        let title = (1..).map(|n| if n == 1 { "query console".to_string() } else { format!("query console {n}") }).find(|t| !taken.contains(t)).unwrap_or_default();
        let text = text.unwrap_or_else(|| if cfg.kind == DbKind::MongoDb { "db.".into() } else { String::new() });
        let mut editor = Editor::new(egui::Id::new(("editor", id)), text, cfg.kind.dialect());
        editor.set_text(editor.text.clone());
        let doc = self.editors.iter().map(|e| e.id).chain(self.tabs.iter().map(|t| t.doc)).max().unwrap_or(0) + 1;
        self.tabs.push(Tab {
            id,
            conn_id: conn_id.to_string(),
            title,
            editor,
            results: Vec::new(),
            bottom: BottomTab::Output,
            output: Vec::new(),
            plan: None,
            fix: None,
            running: None,
            manual_tx: false,
            in_tx: false,
            session: None,
            state: ConnState::Idle,
            caps: Capabilities::default(),
            tool: None,
            after_job: None,
            doc,
            synced: 0,
            file_path: None,
            saved_version: None,
            param_values: HashMap::new(),
        });
        self.active = self.tabs.len() - 1;
        self.ensure_catalog(conn_id, ctx);
        self.explorer.reveal = Some(conn_id.to_string());
        self.active
    }

    fn open_sql_file_tab(&mut self, conn_id: String, title: String, path: std::path::PathBuf, text: String) -> usize {
        let id = self.id();
        let dialect = self.conn(&conn_id).map(|c| c.kind.dialect()).unwrap_or(Dialect::Postgres);
        let mut editor = Editor::new(egui::Id::new(("editor", id)), text, dialect);
        editor.set_text(editor.text.clone());
        let saved_version = (std::fs::read_to_string(&path).ok().as_deref() == Some(editor.text.as_str()))
            .then_some(editor.version());
        editor.clear_undo();
        editor.select(0..0);
        let doc = self.editors.iter().map(|e| e.id).chain(self.tabs.iter().map(|t| t.doc)).max().unwrap_or(0) + 1;
        self.tabs.push(Tab {
            id,
            conn_id,
            title,
            editor,
            results: Vec::new(),
            bottom: BottomTab::Output,
            output: Vec::new(),
            plan: None,
            fix: None,
            running: None,
            manual_tx: false,
            in_tx: false,
            session: None,
            state: ConnState::Idle,
            caps: Capabilities::default(),
            tool: None,
            after_job: None,
            doc,
            synced: 0,
            file_path: Some(path),
            saved_version,
            param_values: HashMap::new(),
        });
        self.active = self.tabs.len() - 1;
        self.active
    }

    fn close_tab(&mut self, idx: usize) {
        if idx < self.tabs.len() {
            // saved first: an empty console leaves the list here, any other
            // stays in the Consoles panel (dimmed) until it's deleted, and
            // Ctrl/⌘ + Shift + T reopens the last one closed
            self.sync_editor(idx);
            let doc = self.tabs[idx].doc;
            if let Some(e) = self.editors.iter().find(|e| e.id == doc).cloned() {
                self.closed_stack.retain(|c| c.id != doc);
                self.closed_stack.push(e);
                if self.closed_stack.len() > 50 {
                    self.closed_stack.remove(0);
                }
                self.editors_dirty.get_or_insert_with(Instant::now);
            }
            if self.tabs[idx].in_tx {
                self.toast("The open transaction was rolled back when the query console closed");
            }
            self.tabs.remove(idx);
            if self.active >= self.tabs.len() {
                self.active = self.tabs.len().saturating_sub(1);
            }
        }
    }

    /// Close several tabs at once (indices in any order).
    fn close_tabs(&mut self, mut idx: Vec<usize>) {
        idx.sort_unstable();
        idx.dedup();
        let keep = self.tabs.get(self.active).map(|t| t.id);
        for i in idx.into_iter().rev() {
            self.close_tab(i);
        }
        if let Some(i) = keep.and_then(|id| self.tabs.iter().position(|t| t.id == id)) {
            self.active = i;
        }
    }

    // ---------- saved consoles ----------

    /// Copy a console's text into its saved copy, or drop the copy when the
    /// console is empty.
    fn sync_editor(&mut self, ti: usize) {
        let Some(t) = self.tabs.get_mut(ti) else { return };
        if t.tool.is_some() || t.synced == t.editor.version() {
            return;
        }
        t.synced = t.editor.version();
        let trimmed = t.editor.text.trim();
        let empty = trimmed.is_empty() || trimmed == "db.";
        let pos = self.editors.iter().position(|e| e.id == t.doc);
        let schema = t.editor.schema().map(str::to_string);
        match (empty, pos) {
            (true, None) => return,
            (true, Some(i)) => {
                self.editors.remove(i);
            }
            (false, Some(i)) => {
                let e = &mut self.editors[i];
                if e.text != t.editor.text {
                    e.updated = now_secs();
                    e.text = t.editor.text.clone();
                }
                e.title = t.title.clone();
                e.conn_id = t.conn_id.clone();
                e.schema = schema;
                e.file_path = t.file_path.clone();
            }
            (false, None) => {
                self.editors.push(SavedEditor { id: t.doc, conn_id: t.conn_id.clone(), title: t.title.clone(), text: t.editor.text.clone(), schema, file_path: t.file_path.clone(), updated: now_secs() });
                // keep the list bounded: drop the oldest closed consoles
                while self.editors.len() > MAX_SAVED_EDITORS {
                    let open: HashSet<u64> = self.tabs.iter().map(|t| t.doc).collect();
                    match self.editors.iter().enumerate().filter(|(_, e)| !open.contains(&e.id)).min_by_key(|(_, e)| e.updated).map(|(i, _)| i) {
                        Some(i) => {
                            self.editors.remove(i);
                        }
                        None => break,
                    }
                }
            }
        }
        self.editors_dirty.get_or_insert_with(Instant::now);
    }

    /// Save consoles to disk a moment after they change (right away when closing).
    fn flush_editors(&mut self, now: bool) {
        for ti in 0..self.tabs.len() {
            self.sync_editor(ti);
        }
        if let Some(at) = self.editors_dirty {
            if now || at.elapsed() > Duration::from_secs(2) {
                if self.persist_editors {
                    self.store.save_editors(&self.editors);
                }
                self.editors_dirty = None;
            }
        }
    }

    /// A connection's consoles that weren't closed (open now, or still open
    /// when DataBug last quit), newest first.
    fn consoles_for(&self, base: &str) -> Vec<&SavedEditor> {
        let mut v: Vec<&SavedEditor> = self.editors.iter().filter(|e| ConnectionConfig::base_id(&e.conn_id) == base && self.conn(&e.conn_id).is_some()).collect();
        v.sort_by(|a, b| b.updated.cmp(&a.updated).then(b.id.cmp(&a.id)));
        v
    }

    fn reopen_editor(&mut self, id: u64, ctx: &egui::Context) {
        if let Some(i) = self.tabs.iter().position(|t| t.doc == id) {
            self.active = i;
            return;
        }
        let Some(e) = self.editors.iter().find(|e| e.id == id).cloned() else { return };
        let ti = if e.conn_id.is_empty() {
            let Some(path) = e.file_path.clone() else {
                self.toast("That query console's connection no longer exists");
                return;
            };
            self.open_sql_file_tab(String::new(), e.title.clone(), path, e.text.clone())
        } else {
            if self.conn(&e.conn_id).is_none() {
                self.toast("That query console's connection no longer exists");
                return;
            }
            self.open_console(&e.conn_id, Some(e.text.clone()), ctx)
        };
        let t = &mut self.tabs[ti];
        t.doc = e.id;
        t.title = e.title;
        t.file_path = e.file_path;
        t.saved_version = t.file_path.as_deref().and_then(|path| {
            (std::fs::read_to_string(path).ok().as_deref() == Some(t.editor.text.as_str()))
                .then_some(t.editor.version())
        });
        t.synced = t.editor.version();
        t.editor.set_schema(e.schema);
        t.editor.clear_undo();
        t.editor.select(0..0);
    }

    fn reopen_last_closed(&mut self, ctx: &egui::Context) {
        let Some(e) = self.closed_stack.pop() else {
            self.toast("No closed query consoles to reopen");
            return;
        };
        let id = e.id;
        if !self.editors.iter().any(|x| x.id == id) {
            self.editors.push(e);
            self.editors_dirty.get_or_insert_with(Instant::now);
        }
        self.reopen_editor(id, ctx);
    }

    fn delete_saved_editor(&mut self, id: u64) {
        self.editors.retain(|e| e.id != id);
        self.closed_stack.retain(|e| e.id != id);
        self.editors_dirty.get_or_insert_with(Instant::now);
    }

    // ---------- console schema ----------

    /// Make `schema` the one this console's unqualified names resolve to.
    fn set_tab_schema(&mut self, ti: usize, schema: String) {
        let Some(cfg) = self.tabs.get(ti).and_then(|t| self.conn(&t.conn_id)).cloned() else { return };
        let t = &mut self.tabs[ti];
        t.editor.set_schema(Some(schema.clone()));
        t.synced = 0;
        let sql = cfg.kind.use_schema_sql(&schema);
        if let Some(s) = &t.session {
            s.send(Cmd::UseSchema(sql.clone()));
        }
        if sql.is_none() && cfg.kind == DbKind::MsSql {
            self.toast(format!("Completion and go to definition now use {schema}. SQL Server still resolves unqualified names in queries with your login's default schema, so qualify them ({schema}.name) when you run"));
        }
    }

    /// Point a console at another database of the same connection.
    fn set_tab_database(&mut self, ti: usize, conn_id: String, ctx: &egui::Context) {
        let new_dialect = self.conn(&conn_id).map(|c| c.kind.dialect());
        let Some(t) = self.tabs.get_mut(ti) else { return };
        if t.conn_id == conn_id {
            return;
        }
        if t.running.is_some() || t.in_tx {
            self.toast("Finish the running query or open transaction first");
            return;
        }
        if let Some(s) = t.session.take() {
            s.abort();
        }
        t.state = ConnState::Idle;
        t.conn_id = conn_id.clone();
        if let Some(d) = new_dialect {
            t.editor.dialect = d;
        }
        t.editor.set_schema(None);
        t.synced = 0;
        self.ensure_catalog(&conn_id, ctx);
    }

    /// What Ctrl/⌘ + B (or Ctrl/⌘ + click) on `at` opens: a routine's or view's
    /// source, or a table's DDL.
    fn definition_action(&self, ti: usize, at: usize) -> Result<Action, String> {
        let t = self.tabs.get(ti).ok_or_else(String::new)?;
        let (schema, name) = name_at(&t.editor.text, at, t.editor.dialect).ok_or("Put the cursor on the name of a procedure, function, view or table")?;
        let cat = &self.catalogs.get(&t.conn_id).ok_or("The schema isn't loaded yet; try again in a moment")?.catalog;
        let preferred = schema.clone().or_else(|| t.editor.schema().map(str::to_string)).unwrap_or_else(|| cat.default_schema.clone());
        let mut order: Vec<&databug_core::SchemaInfo> = cat.schema(&preferred).into_iter().collect();
        if schema.is_none() {
            order.extend(cat.schemas.iter().filter(|s| !s.name.eq_ignore_ascii_case(&preferred)));
        }
        let rank = |k: ObjectKind| ObjectKind::DISPLAY_ORDER.iter().position(|x| *x == k).unwrap_or(99);
        for s in order {
            if let Some(o) = s.objects.iter().filter(|o| o.name.eq_ignore_ascii_case(&name) && o.kind.has_source()).min_by_key(|o| rank(o.kind)) {
                return Ok(Action::EditObject(t.conn_id.clone(), s.name.clone(), SourceRef::from_object(o)));
            }
            if let Some(tb) = s.table(&name) {
                return match tb.kind {
                    ObjectKind::Table => Ok(Action::OpenDdl(t.conn_id.clone(), s.name.clone(), tb.name.clone())),
                    ObjectKind::View | ObjectKind::MaterializedView => Ok(Action::EditObject(t.conn_id.clone(), s.name.clone(), SourceRef::relation(&tb.name, tb.kind))),
                    _ => Err(format!("{} has no definition to open", tb.name)),
                };
            }
        }
        Err(format!("No procedure, function, view or table named {name} in the loaded schema"))
    }

    fn goto_definition(&mut self, ti: usize, at: usize) -> Option<Action> {
        match self.definition_action(ti, at) {
            Ok(a) => {
                // already open: switch to it
                let open = match &a {
                    Action::EditObject(id, _, r) => self.tabs.iter().position(|t| &t.conn_id == id && t.title == r.name),
                    Action::OpenDdl(id, _, table) => self.tabs.iter().position(|t| &t.conn_id == id && t.title == format!("{table} DDL")),
                    _ => None,
                };
                match open {
                    Some(i) => {
                        self.active = i;
                        None
                    }
                    None => Some(a),
                }
            }
            Err(e) => {
                if !e.is_empty() {
                    self.toast(e);
                }
                None
            }
        }
    }

    // ---------- running ----------

    /// Statements the run command applies to: the selection, the whole
    /// script, or the statement under the cursor.
    fn targets(tab: &Tab, script: bool) -> Vec<(String, Range<usize>)> {
        let d = tab.editor.dialect;
        let text = &tab.editor.text;
        if let Some(sel) = tab.editor.selection.clone().filter(|_| tab.editor.selected_text().is_some()) {
            let part = &text[sel.clone()];
            return split_batches(part, d).into_iter().map(|r| (part[r.clone()].to_string(), sel.start + r.start..sel.start + r.end)).collect();
        }
        if script {
            return split_batches(text, d).into_iter().map(|r| (text[r.clone()].to_string(), r)).collect();
        }
        statement_at(text, tab.editor.cursor, d).map(|r| vec![(text[r.clone()].to_string(), r)]).unwrap_or_default()
    }

    fn request_run(&mut self, script: bool, explain: Option<bool>, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        if self.conn(&tab.conn_id).is_none() {
            self.toast("Choose a connection to run this file");
            return;
        }
        if tab.running.is_some() {
            self.toast("A query is already running in this query console");
            return;
        }
        let mut stmts = Self::targets(tab, script);
        // Run (a toolbar button or menu) took the focus: give it back to the
        // editor, which only shows its selection while focused, so the
        // highlighted text stays selected and can run again
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.editor.focus();
        }
        let Some(tab) = self.tabs.get(self.active) else { return };
        if explain.is_some() {
            stmts.truncate(1);
        }
        if stmts.is_empty() {
            self.toast("Nothing to run here");
            return;
        }
        let tab_id = tab.id;
        let dialect = tab.editor.dialect;
        let stmt_texts: Vec<&str> = stmts.iter().map(|(s, _)| s.as_str()).collect();
        let params = databug_sql::params::find_params_in_stmts(&stmt_texts, dialect);
        if !params.is_empty() {
            let prev = tab.param_values.clone();
            self.params = Some(ParamsDialog::new(tab_id, params, &prev, stmts, explain, None));
            return;
        }
        self.check_and_dispatch(tab_id, stmts, explain, None, ctx);
    }

    fn check_and_dispatch(&mut self, tab_id: u64, stmts: Vec<(String, Range<usize>)>, explain: Option<bool>, edit_refresh: Option<usize>, ctx: &egui::Context) {
        let Some(ti) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        let Some(cfg) = self.conn(&self.tabs[ti].conn_id).cloned() else { return };
        let d = cfg.kind.dialect();
        let analyze_runs = explain == Some(true);
        let mut reasons = Vec::new();
        // a SQL Server batch that runs whole is checked statement by statement
        let parts: Vec<&str> = stmts.iter().flat_map(|(s, _)| statement_parts(s, d).into_iter().map(move |r| &s[r])).collect();
        for s in parts {
            let kind = classify(s, d);
            if explain.is_some() && !analyze_runs {
                continue;
            }
            if cfg.read_only && kind.modifies() && !(analyze_runs && kind != StatementKind::Ddl) {
                let t = &mut self.tabs[ti];
                t.output.push(LogLine { at: now_hms(), kind: LogKind::Error, text: format!("Blocked: {} is read-only", cfg.name), sql: Some(one_line(s, 160)) });
                t.bottom = BottomTab::Output;
                return;
            }
            for dz in dangers(s, d) {
                reasons.push(format!("{} — {}", dz.message(), one_line(s, 80)));
            }
            if cfg.production && kind.modifies() && !analyze_runs {
                reasons.push(format!("Changes data on production connection “{}” — {}", cfg.name, one_line(s, 80)));
            }
        }
        reasons.dedup();
        if !reasons.is_empty() {
            self.confirm = Some(Confirm { tab_id, title: if cfg.production { "Run on production?".into() } else { "Run this statement?".into() }, reasons, stmts, explain, edit_refresh });
            return;
        }
        self.dispatch(ti, stmts, explain, edit_refresh, ctx);
    }

    fn dispatch(&mut self, ti: usize, mut stmts: Vec<(String, Range<usize>)>, explain: Option<bool>, edit_refresh: Option<usize>, ctx: &egui::Context) {
        let job = self.id();
        let Some(cfg) = self.conn(&self.tabs[ti].conn_id).cloned() else { return };
        self.disconnected.remove(ConnectionConfig::base_id(&cfg.id));
        self.failed.remove(ConnectionConfig::base_id(&cfg.id));
        if self.tabs[ti].session.is_none() {
            let sid = self.tabs[ti].id;
            let s = self.spawn_session(sid, &cfg, ctx);
            if let Some(schema) = self.tabs[ti].editor.schema() {
                s.send(Cmd::UseSchema(cfg.kind.use_schema_sql(schema)));
            }
            self.tabs[ti].session = Some(s);
        }
        let d = cfg.kind.dialect();
        let kind_tx = cfg.kind.supports_transactions();
        let limit = self.settings.row_limit;
        let tab = &mut self.tabs[ti];
        if let Some(analyze) = explain {
            let (sql, range) = stmts.remove(0);
            tab.editor.running = Some(range.clone());
            tab.output.push(LogLine { at: now_hms(), kind: LogKind::Info, text: if analyze { "Explain analyze".into() } else { "Explain plan".into() }, sql: Some(one_line(&sql, 200)) });
            tab.running = Some(Running { job, started: Instant::now(), stmts: vec![(sql.clone(), range)], done: 0, explain: true, analyze, edit_refresh: None, had_error: false, refresh_after: false, changes_schema: false, done_toast: None, result_for_stmt: HashMap::new() });
            tab.session.as_ref().unwrap().send(Cmd::Explain { job, stmt: sql, analyze });
            return;
        }
        // manual transaction mode: open a transaction before the first change
        if tab.manual_tx && !tab.in_tx && kind_tx && stmts.iter().any(|(s, _)| classify(s, d).modifies()) {
            let r = stmts[0].1.start..stmts[0].1.start;
            stmts.insert(0, (d.begin_sql().to_string(), r));
        }
        if edit_refresh.is_none() {
            tab.results.clear();
            tab.plan = None;
            tab.fix = None;
        }
        let first = stmts.first().map(|s| s.1.start).unwrap_or(0);
        let last = stmts.last().map(|s| s.1.end).unwrap_or(0);
        tab.editor.running = (first < last).then_some(first..last);
        tab.editor.error = None;
        let n = stmts.len();
        tab.output.push(LogLine {
            at: now_hms(),
            kind: LogKind::Info,
            text: if n == 1 { "Running".into() } else { format!("Running {n} statements") },
            sql: (n == 1).then(|| one_line(&stmts[0].0, 200)),
        });
        tab.session.as_ref().unwrap().send(Cmd::Execute { job, stmts: stmts.iter().map(|s| s.0.clone()).collect(), opts: ExecOptions { row_limit: limit } });
        let (refresh_after, done_toast) = tab.after_job.take().unwrap_or((false, None));
        // a query that creates, alters or drops something reloads the schema
        // when it finishes, even if a later statement failed
        let d = tab.editor.dialect;
        let changes_schema = edit_refresh.is_none() && stmts.iter().any(|(s, _)| statement_parts(s, d).into_iter().any(|r| changes_schema(&s[r], d)));
        tab.running = Some(Running { job, started: Instant::now(), stmts, done: 0, explain: false, analyze: false, edit_refresh, had_error: false, refresh_after, changes_schema, done_toast, result_for_stmt: HashMap::new() });
    }

    fn tx_command(&mut self, sql: &str, ctx: &egui::Context) {
        if let Some(t) = self.tabs.get(self.active) {
            if t.running.is_some() {
                return;
            }
            let ti = self.active;
            let r = t.editor.cursor..t.editor.cursor;
            self.dispatch(ti, vec![(sql.to_string(), r)], None, Some(usize::MAX), ctx);
        }
    }

    // ---------- events ----------

    fn pump_events(&mut self, ctx: &egui::Context) {
        let mut sources_done = Vec::new();
        let mut reload_virtuals = Vec::new();
        self.pump_inner(&mut sources_done, &mut reload_virtuals);
        // the connection signed in: now reload its extra databases, one sign-in each
        for base in reload_virtuals {
            let ids: Vec<String> = self.virtuals.iter().filter(|v| ConnectionConfig::base_id(&v.id) == base && self.catalogs.contains_key(&v.id)).map(|v| v.id.clone()).collect();
            for id in ids {
                self.refresh_catalog(&id, ctx);
            }
        }
        for (req, results) in sources_done {
            self.sources_arrived(req, results, ctx);
        }
        for (req, result) in std::mem::take(&mut self.attachments_done) {
            self.attachment_arrived(req, result);
        }
        self.poll_compare(ctx);
        self.pump_fixes(ctx);
    }

    /// Send failed statements waiting for Claude, and collect its answers.
    fn pump_fixes(&mut self, ctx: &egui::Context) {
        let auto_insert = self.settings.ai_auto_insert;
        for ti in 0..self.tabs.len() {
            let Some(fix) = self.tabs[ti].fix.as_mut() else { continue };
            let arrived = fix.rx.is_some();
            fix.poll();
            if let Some(Ok((code, notes))) = fix.result.clone().filter(|_| auto_insert && arrived && fix.rx.is_none()) {
                let tab = &mut self.tabs[ti];
                if apply_fix(&mut tab.editor, tab.fix.as_ref().unwrap(), &code) {
                    tab.fix = None;
                    self.toast(auto_insert_toast("Claude replaced the failed statement", &notes));
                }
                // the statement changed since it ran: the card stays, to copy from
                continue;
            }
            if !fix.pending {
                continue;
            }
            fix.pending = false;
            let (stmt, error) = (fix.stmt.clone(), fix.error.clone());
            let conn_id = self.tabs[ti].conn_id.clone();
            let Some(kind) = self.conn(&conn_id).map(|c| c.kind) else { continue };
            let schema = self.tabs[ti].editor.schema().map(str::to_string);
            // the tables the statement names; all of the schema when it names
            // none that exist (a misspelt table is a common failure)
            let ctx_text = self
                .catalog(&conn_id)
                .map(|c| {
                    let sch = schema.clone().unwrap_or_else(|| c.default_schema.clone());
                    let named = crate::ai::tables_in(c, &[&stmt]);
                    if named.schemas.is_empty() { crate::ai::schema_context(c, &sch, kind) } else { crate::ai::schema_context(&named, &sch, kind) }
                })
                .unwrap_or_default();
            let prompt = crate::ai::build_fix_prompt(kind, &ctx_text, &stmt, &error);
            if let Some(fix) = self.tabs[ti].fix.as_mut() {
                fix.rx = Some(crate::ai::start(prompt, ctx.clone()));
                fix.result = None;
            }
        }
    }

    fn pump_inner(&mut self, sources_done: &mut SourcesDone, reload_virtuals: &mut Vec<String>) {
        let claude = crate::ai::claude_path().is_some();
        let auto_fix = self.settings.ai_on_error;
        while let Ok((sid, ev)) = self.rx.try_recv() {
            if sid & META_BIT != 0 {
                let Some(conn_id) = self.meta.iter().find(|(_, s)| s.id == sid).map(|(k, _)| k.clone()) else { continue };
                let is_connect_failure = matches!(ev, Ev::ConnectFailed(_));
                match ev {
                    Ev::Catalog(Ok(cat)) => {
                        self.store.save_catalog(&conn_id, &cat);
                        let e = self.catalogs.entry(conn_id.clone()).or_insert(CatalogEntry { catalog: Catalog::default(), generation: 0, loading: false, error: None });
                        e.catalog = cat;
                        e.generation += 1;
                        e.loading = false;
                        e.error = None;
                    }
                    Ev::Sources { req, results } => {
                        sources_done.push((req, results));
                    }
                    Ev::Attachment { req, result } => {
                        self.attachments_done.push((req, result));
                    }
                    Ev::Databases(r) => {
                        let d = self.databases.entry(conn_id.clone()).or_insert(DbList { names: Vec::new(), current: String::new(), loading: false, error: None });
                        d.loading = false;
                        match r {
                            Ok((names, current)) => {
                                d.names = names;
                                d.current = current;
                                d.error = None;
                            }
                            Err(e) => d.error = Some(e),
                        }
                    }
                    Ev::Connecting => {
                        self.meta_state.insert(conn_id.clone(), ConnState::Connecting);
                    }
                    Ev::Dropped => {
                        self.meta_state.insert(conn_id.clone(), ConnState::Idle);
                    }
                    Ev::Connected(_) => {
                        self.meta_state.insert(conn_id.clone(), ConnState::Connected);
                        let base = ConnectionConfig::base_id(&conn_id).to_string();
                        self.failed.remove(&base);
                        if conn_id == base && self.pending_virtual_refresh.remove(&base) {
                            reload_virtuals.push(base);
                        }
                    }
                    Ev::Catalog(Err(msg)) | Ev::ConnectFailed(msg) => {
                        if is_connect_failure {
                            self.meta_state.remove(&conn_id);
                            let base = ConnectionConfig::base_id(&conn_id).to_string();
                            self.failed.insert(base.clone(), msg.clone());
                            self.pending_virtual_refresh.remove(&base);
                        }
                        if let Some(d) = self.databases.get_mut(&conn_id).filter(|d| d.loading) {
                            d.loading = false;
                            d.error = Some(msg.clone());
                        }
                        if let Some(e) = self.catalogs.get_mut(&conn_id) {
                            e.loading = false;
                            e.error = Some(msg);
                        }
                        self.meta.remove(&conn_id);
                    }
                    _ => {}
                }
                continue;
            }
            let Some(ti) = self.tabs.iter().position(|t| t.id == sid) else { continue };
            let conn_id = self.tabs[ti].conn_id.clone();
            let cfg = self.conn(&conn_id).cloned();
            let mut history: Option<HistoryEntry> = None;
            let mut follow_refresh = false;
            let mut follow_toast: Option<String> = None;
            {
                let catalog = self.catalogs.get(&conn_id).map(|e| &e.catalog);
                let tab = &mut self.tabs[ti];
                let d = tab.editor.dialect;
                let couch = cfg.as_ref().is_some_and(|c| c.kind == databug_core::DbKind::CouchDb);
                match ev {
                    Ev::Connecting => tab.state = ConnState::Connecting,
                    Ev::Connected(caps) => {
                        tab.state = ConnState::Connected;
                        tab.caps = caps;
                        self.failed.remove(ConnectionConfig::base_id(&conn_id));
                    }
                    Ev::ConnectFailed(msg) => {
                        tab.state = ConnState::Failed(msg.clone());
                        tab.output.push(LogLine { at: now_hms(), kind: LogKind::Error, text: format!("Couldn't connect: {msg}"), sql: None });
                        tab.output.push(LogLine { at: now_hms(), kind: LogKind::Warn, text: "DataBug won't sign in again on its own; check the connection settings, then run again or choose Retry".into(), sql: None });
                        tab.session = None;
                        self.failed.insert(ConnectionConfig::base_id(&conn_id).to_string(), msg);
                    }
                    Ev::Dropped => {
                        tab.state = ConnState::Idle;
                        if tab.in_tx {
                            tab.output.push(LogLine { at: now_hms(), kind: LogKind::Warn, text: "The connection was reset, so the open transaction was rolled back".into(), sql: None });
                        }
                        tab.in_tx = false;
                    }
                    Ev::Catalog(_) | Ev::Sources { .. } | Ev::Databases(_) | Ev::Attachment { .. } => {}
                    Ev::Query { job, idx, ev } => {
                        let Some(run) = tab.running.as_mut().filter(|r| r.job == job) else { continue };
                        match ev {
                            QueryEvent::Columns(cols) => {
                                let n = tab.results.len() + 1;
                                let sql = run.stmts.get(idx).map(|s| s.0.clone()).unwrap_or_default();
                                let src = single_table_source(&sql, d);
                                let title = src.as_ref().map(|t| t.name.clone()).unwrap_or_else(|| format!("Result {n}"));
                                let mut view = ResultView::new(title, cols, d, run.job * 100 + idx as u64);
                                if d == Dialect::Mongo {
                                    // documents: open in the document view when they have ids
                                    let collection = match databug_sql::mongo::parse(sql.trim().trim_end_matches(';')) {
                                        Ok(databug_sql::mongo::MongoStatement::Command { collection, .. }) => collection,
                                        _ => None,
                                    };
                                    let has_id = view.columns.iter().any(|c| c.name == "_id");
                                    let mut dv = crate::docview::DocView::new(collection, couch, has_id);
                                    dv.source = sql.trim().trim_end_matches(';').to_string();
                                    if let Some((_, id)) = self.doc_reselect.take_if(|(t, _)| *t == tab.id) {
                                        dv.select_id(&id);
                                    }
                                    view.docs = Some(dv);
                                }
                                if let (Some(src), Some(cat)) = (src, catalog) {
                                    if let Some(t) = cat.find_table(src.schema.as_deref(), &src.name) {
                                        let pk_cols: Vec<usize> = t.primary_key().iter().filter_map(|pk| view.columns.iter().position(|c| c.name.eq_ignore_ascii_case(&pk.name))).collect();
                                        if !pk_cols.is_empty() && pk_cols.len() == t.primary_key().len() && t.kind == ObjectKind::Table {
                                            let schema = cat.tables().find(|(_, tt)| std::ptr::eq(*tt, t)).map(|(s, _)| s.name.clone()).unwrap_or_default();
                                            let qualified = if d == Dialect::Sqlite && schema == "main" { d.quote_ident(&t.name) } else { format!("{}.{}", d.quote_ident(&schema), d.quote_ident(&t.name)) };
                                            let numeric = view.columns.iter().map(|c| c.is_numeric() || t.column(&c.name).map(|ci| databug_core::ColumnMeta::new("", ci.data_type.clone()).is_numeric()).unwrap_or(false)).collect();
                                            view.edit_target = Some(EditTarget { qualified, pk_cols, numeric });
                                        }
                                    }
                                }
                                tab.results.push(view);
                                run.result_for_stmt.insert(idx, tab.results.len() - 1);
                                if !matches!(tab.bottom, BottomTab::Result(_)) || tab.results.len() == 1 {
                                    tab.bottom = BottomTab::Result(tab.results.len() - 1);
                                }
                            }
                            QueryEvent::Rows(rows) => {
                                if let Some(&ri) = run.result_for_stmt.get(&idx) {
                                    tab.results[ri].append(rows);
                                }
                            }
                            QueryEvent::Truncated => {
                                if let Some(&ri) = run.result_for_stmt.get(&idx) {
                                    tab.results[ri].truncated = true;
                                }
                            }
                            QueryEvent::Affected(_) if run.stmts.get(idx).map(|s| matches!(classify(&s.0, d), StatementKind::Transaction | StatementKind::Ddl)).unwrap_or(false) => {}
                            QueryEvent::Affected(n) => {
                                tab.output.push(LogLine { at: now_hms(), kind: LogKind::Ok, text: format!("{} row{} affected", group(n as usize), if n == 1 { "" } else { "s" }), sql: None });
                            }
                            QueryEvent::Message(m) => tab.output.push(LogLine { at: now_hms(), kind: LogKind::Info, text: m, sql: None }),
                        }
                    }
                    Ev::StmtDone { job, idx, elapsed, error } => {
                        let Some(run) = tab.running.as_mut().filter(|r| r.job == job) else { continue };
                        run.done = idx + 1;
                        let (sql, range) = run.stmts.get(idx).cloned().unwrap_or_default();
                        if let Some(&ri) = run.result_for_stmt.get(&idx) {
                            tab.results[ri].elapsed = Some(elapsed);
                            let rows = tab.results[ri].row_count();
                            tab.output.push(LogLine { at: now_hms(), kind: LogKind::Ok, text: format!("{} row{} in {}{}", group(rows), if rows == 1 { "" } else { "s" }, fmt_duration(elapsed), if tab.results[ri].truncated { " (row limit reached)" } else { "" }), sql: None });
                        } else if error.is_none() {
                            tab.output.push(LogLine { at: now_hms(), kind: LogKind::Ok, text: format!("Completed in {}", fmt_duration(elapsed)), sql: Some(one_line(&sql, 120)) });
                        }
                        match &error {
                            Some(e) => {
                                run.had_error = true;
                                tab.output.push(LogLine { at: now_hms(), kind: LogKind::Error, text: e.clone(), sql: Some(one_line(&sql, 200)) });
                                if claude && crate::ai::worth_fixing(e) {
                                    tab.fix = Some(crate::ai::Fix::new(sql.clone(), range.clone(), e.clone(), auto_fix));
                                }
                                tab.editor.error = (!range.is_empty()).then_some(range);
                                tab.bottom = BottomTab::Output;
                            }
                            None => {
                                if classify(&sql, d) == StatementKind::Transaction {
                                    let up = sql.trim_start().to_ascii_uppercase();
                                    tab.in_tx = up.starts_with("BEGIN") || up.starts_with("START");
                                }
                            }
                        }
                        if run.edit_refresh != Some(usize::MAX) {
                            history = Some(HistoryEntry { at: now_secs(), connection: cfg.as_ref().map(|c| c.name.clone()).unwrap_or_default(), sql: crate::store::redact_secrets(&sql), ms: elapsed.as_millis() as u64, ok: error.is_none() });
                        }
                    }
                    Ev::JobDone { job } => {
                        if tab.running.as_ref().map(|r| r.job == job).unwrap_or(false) {
                            let run = tab.running.take().unwrap();
                            if let Some(ri) = run.edit_refresh.filter(|i| *i != usize::MAX) {
                                if !run.had_error {
                                    if let Some(v) = tab.results.get_mut(ri) {
                                        v.edits_applied();
                                    }
                                    tab.output.push(LogLine { at: now_hms(), kind: LogKind::Ok, text: "Changes saved".into(), sql: None });
                                    tab.bottom = BottomTab::Result(ri);
                                }
                            }
                            if tab.results.is_empty() && !run.had_error && !matches!(tab.bottom, BottomTab::History) {
                                tab.bottom = BottomTab::Output;
                            }
                            tab.editor.running = None;
                            if let Some(s) = tab.session.as_mut() {
                                s.job_finished();
                            }
                            if run.changes_schema {
                                follow_refresh = true;
                            }
                            if !run.had_error {
                                if run.refresh_after {
                                    follow_refresh = true;
                                }
                                if let Some(t) = run.done_toast {
                                    follow_toast = Some(t);
                                }
                            }
                        }
                    }
                    Ev::Plan { job, result, elapsed } => {
                        if tab.running.as_ref().map(|r| r.job == job).unwrap_or(false) {
                            let run = tab.running.take().unwrap();
                            tab.editor.running = None;
                            match result {
                                Ok(plan) => {
                                    tab.plan = Some(PlanView::new(plan, run.analyze, elapsed, run.stmts.first().map(|s| s.0.clone()).unwrap_or_default()));
                                    tab.bottom = BottomTab::Plan;
                                    tab.output.push(LogLine { at: now_hms(), kind: LogKind::Ok, text: format!("Plan ready in {}", fmt_duration(elapsed)), sql: None });
                                }
                                Err(e) => {
                                    tab.output.push(LogLine { at: now_hms(), kind: LogKind::Error, text: e, sql: None });
                                    tab.bottom = BottomTab::Output;
                                }
                            }
                            if let Some(s) = tab.session.as_mut() {
                                s.job_finished();
                            }
                        }
                    }
                }
                if tab.output.len() > 2000 {
                    tab.output.drain(..500);
                }
            }
            if follow_refresh {
                self.refreshed.remove(&conn_id);
                self.refresh_after_ddl(&conn_id);
            }
            if let Some(t) = follow_toast {
                self.toast(t);
            }
            if let Some(h) = history {
                self.store.append_history(&h);
                self.history.push(h);
                if self.history.len() > 5000 {
                    self.history.drain(..1000);
                }
            }
        }
    }

    // ---------- actions ----------

    fn apply(&mut self, a: Action, ctx: &egui::Context) {
        match a {
            Action::NewConsole(id) => {
                self.open_console(&id, None, ctx);
            }
            Action::NewConsoleIn(id, schema) => {
                let ti = self.open_console(&id, None, ctx);
                // Mongo and Redis consoles have no schema to switch to
                let schemas = self.conn(&id).map(|c| !matches!(c.kind.dialect(), Dialect::Mongo | Dialect::Redis)).unwrap_or(false);
                if schemas && !schema.is_empty() {
                    self.set_tab_schema(ti, schema);
                }
            }
            Action::SelectTop(id, schema, table) => {
                let Some(cfg) = self.conn(&id).cloned() else { return };
                let default = self.catalog(&id).map(|c| c.default_schema.clone()).unwrap_or_default();
                let sql = if cfg.kind.dialect() == Dialect::Redis {
                    let ty = self.catalog(&id).and_then(|c| c.find_table(Some(&schema), &table)).and_then(|t| t.columns.first()).map(|c| c.data_type.clone()).unwrap_or_default();
                    redis_view(&table, &ty)
                } else {
                    select_top(cfg.kind.dialect(), &schema, &table, &default)
                };
                // run it without writing it into the editor: only the results show up
                let stmt = sql.trim_end_matches(';').to_string();
                self.run_quietly(&id, stmt, ctx);
            }
            Action::OpenDdl(id, schema, table) => {
                let Some(cfg) = self.conn(&id).cloned() else { return };
                let text = self.catalog(&id).and_then(|c| c.find_table(Some(&schema), &table)).map(|t| ddl(cfg.kind.dialect(), &schema, t));
                if let Some(text) = text {
                    let ti = self.open_console(&id, Some(text), ctx);
                    self.tabs[ti].title = format!("{table} DDL");
                }
            }
            Action::Refresh(id) => {
                // automatic loads of a connection whose sign-in failed are dropped;
                // the user retries with Retry / Connect / Refresh schema (Action::Retry)
                if !self.is_failed(&id) {
                    self.refresh_catalog(&id, ctx);
                }
            }
            Action::RefreshCurrent => {
                // the open console's database, else the one selected in the explorer
                let from_tab = self.tabs.get(self.active).filter(|t| t.tool.is_none()).map(|t| t.conn_id.clone());
                let from_tree = self.explorer.selected.as_deref().and_then(|k| {
                    let mut parts = k.splitn(3, ':');
                    let (kind, id) = (parts.next()?, parts.next()?);
                    let id = match (kind, parts.next()) {
                        ("d", Some(db)) if !db.is_empty() => format!("{id}@{db}"),
                        _ => id.to_string(),
                    };
                    self.conn(&id).is_some().then_some(id)
                });
                let only = (self.connections.len() == 1).then(|| self.connections[0].id.clone());
                // what's selected in the explorer wins: the button sits there
                match from_tree.or(from_tab).or(only) {
                    Some(id) => {
                        let name = self.conn(&id).map(|c| c.name.clone()).unwrap_or_default();
                        // a connection's other databases shown in the tree reload too
                        let extra: Vec<String> = if id.contains('@') {
                            Vec::new()
                        } else {
                            self.catalogs.keys().filter(|k| k.split_once('@').map(|(b, _)| b == id).unwrap_or(false)).cloned().collect()
                        };
                        self.apply(Action::Retry(id), ctx);
                        for v in extra {
                            self.refresh_catalog(&v, ctx);
                        }
                        self.toast(format!("Refreshing {name}…"));
                    }
                    None => self.toast("Open a query console or select a connection to refresh"),
                }
            }
            Action::Retry(id) => {
                self.clear_failure(&id);
                self.disconnected.remove(ConnectionConfig::base_id(&id));
                self.refresh_catalog(&id, ctx);
            }
            Action::SetSchemas(id, list) => {
                if let Some((base, db)) = id.split_once('@') {
                    if let Some(c) = self.connections.iter_mut().find(|c| c.id == base) {
                        match list {
                            Some(l) => c.database_schemas.insert(db.to_string(), l),
                            None => c.database_schemas.remove(db),
                        };
                    }
                } else if let Some(c) = self.connections.iter_mut().find(|c| c.id == id) {
                    c.visible_schemas = list;
                }
                self.store.save_connections(&self.connections);
                self.rebuild_virtuals();
            }
            Action::SetDatabases(id, list) => {
                if let Some(c) = self.connections.iter_mut().find(|c| c.id == id) {
                    c.visible_databases = list.map(|l| {
                        let mut v: Vec<String> = Vec::new();
                        for d in l {
                            if !v.contains(&d) {
                                v.push(d);
                            }
                        }
                        v
                    });
                    self.store.save_connections(&self.connections);
                }
                self.rebuild_virtuals();
                self.explorer.open_key(format!("c:{id}"));
            }
            Action::LoadDatabases(id) => {
                if self.is_failed(&id) {
                    self.toast("This connection failed to sign in. Fix its settings or choose Retry first");
                } else if self.ensure_meta(&id, ctx) {
                    self.meta[&id].send(Cmd::ListDatabases);
                    let d = self.databases.entry(id.clone()).or_insert(DbList { names: Vec::new(), current: String::new(), loading: false, error: None });
                    d.loading = true;
                    d.error = None;
                    self.disconnected.remove(&id);
                }
            }
            Action::Disconnect(id) => {
                self.disconnect(&id);
                self.disconnected.insert(id.clone());
                // collapse it: an open node on a disconnected connection reads as
                // "expanded again" and would sign back in
                self.explorer.close_connection(&id);
                let name = self.conn(&id).map(|c| c.name.clone()).unwrap_or_default();
                self.toast(format!("Disconnected from {name}"));
            }
            Action::Connect(id) => {
                self.disconnected.remove(&id);
                self.clear_failure(&id);
                // its node opens once it's connected (or shows why it couldn't)
                self.explorer.open_when_connected(&id);
                // sign in once; the extra databases reload only after that works
                self.pending_virtual_refresh.insert(id.clone());
                self.refresh_catalog(&id, ctx);
            }
            Action::MoveConn(id, to) => {
                let mut order: Vec<String> = self.visible_connections().iter().map(|c| c.id.clone()).collect();
                if let Some(from) = order.iter().position(|c| *c == id) {
                    let to = if from < to { to - 1 } else { to }.min(order.len() - 1);
                    if from != to {
                        let item = order.remove(from);
                        order.insert(to, item);
                        match self.settings.current_project.clone().and_then(|pid| self.projects.iter_mut().find(|p| p.id == pid)) {
                            Some(pr) => {
                                pr.connections = order;
                                self.store.save_projects(&self.projects);
                            }
                            None => {
                                self.connections.sort_by_key(|c| order.iter().position(|o| *o == c.id).unwrap_or(usize::MAX));
                                self.store.save_connections(&self.connections);
                            }
                        }
                    }
                }
            }
            Action::ExecRoutine(id, schema, obj) => {
                let Some(cfg) = self.conn(&id).cloned() else { return };
                let d = cfg.kind.dialect();
                let Some(sql) = databug_sql::ddl::exec_template(d, &schema, &obj.name, obj.kind, &obj.detail) else { return };
                let has_params = sql.contains("NULL");
                if !has_params {
                    self.run_quietly(&id, sql.trim_end_matches(';').to_string(), ctx);
                    return;
                }
                let ti = match self.tabs.get(self.active).filter(|t| t.conn_id == id && t.running.is_none() && t.tool.is_none()) {
                    Some(_) => self.active,
                    None => self.open_console(&id, None, ctx),
                };
                let tab = &mut self.tabs[ti];
                let mut text = tab.editor.text.trim_end().to_string();
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                let start = text.len();
                text.push_str(&sql);
                tab.editor.set_text(text);
                let end = tab.editor.text.len();
                self.active = ti;
                // select the statement so Ctrl/⌘ + Enter runs it once the arguments are filled in
                self.tabs[ti].editor.select(start..end);
                self.toast(format!("Fill in the arguments of {}, then run with Ctrl/⌘ + Enter", obj.name));
            }
            Action::SearchDatabase => self.open_db_search(None),
            Action::SwitchProject(id) => {
                self.settings.current_project = id;
                self.store.save_settings(&self.settings);
            }
            Action::SaveProject(id, name) => {
                match id.and_then(|id| self.projects.iter_mut().find(|p| p.id == id)) {
                    Some(pr) => pr.name = name,
                    None => {
                        let id = ConnectionConfig::new(DbKind::Sqlite).id;
                        self.projects.push(Project { id: id.clone(), name: name.clone(), connections: Vec::new() });
                        self.settings.current_project = Some(id);
                        self.store.save_settings(&self.settings);
                        self.toast(format!("Project “{name}” created. New connections are added to it; right-click a connection → Add to project to bring existing ones in"));
                    }
                }
                self.store.save_projects(&self.projects);
            }
            Action::DeleteProject(id) => {
                self.projects.retain(|p| p.id != id);
                if self.settings.current_project.as_deref() == Some(id.as_str()) {
                    self.settings.current_project = None;
                    self.store.save_settings(&self.settings);
                }
                self.store.save_projects(&self.projects);
            }
            Action::AddToProject(conn, pid) => {
                if let Some(pr) = self.projects.iter_mut().find(|p| p.id == pid) {
                    if !pr.connections.contains(&conn) {
                        pr.connections.push(conn);
                    }
                    let name = pr.name.clone();
                    self.store.save_projects(&self.projects);
                    self.toast(format!("Added to {name}"));
                }
            }
            Action::RemoveFromProject(conn) => {
                if let Some(pid) = self.settings.current_project.clone() {
                    if let Some(pr) = self.projects.iter_mut().find(|p| p.id == pid) {
                        pr.connections.retain(|c| *c != conn);
                        self.store.save_projects(&self.projects);
                    }
                }
            }
            Action::EditConn(id) => {
                if let Some(cfg) = self.conn(&id).cloned() {
                    let pw = self.store.password(&id).unwrap_or_default();
                    let mut d = ConnDialog::new(cfg, pw, false);
                    d.ssh_secret = self.store.password(&databug_core::SshTunnel::secret_id(&id)).unwrap_or_default();
                    if let Some(cat) = self.catalog(&id) {
                        d.known_schemas = cat.schemas.iter().map(|s| s.name.clone()).collect();
                        d.default_schema = cat.default_schema.clone();
                    }
                    self.dialog = Some(d);
                    self.editing_conn = Some(id);
                }
            }
            Action::RenameConn(id, name) => {
                if let Some(c) = self.connections.iter_mut().find(|c| c.id == id) {
                    c.name = name;
                    self.store.save_connections(&self.connections);
                    self.rebuild_virtuals();
                }
            }
            Action::DuplicateConn(id) => {
                if let Some(mut cfg) = self.conn(&id).cloned() {
                    let pw = self.store.password(&id).unwrap_or_default();
                    let ssh = self.store.password(&databug_core::SshTunnel::secret_id(&id)).unwrap_or_default();
                    cfg.id = ConnectionConfig::new(cfg.kind).id;
                    cfg.name = format!("{} copy", cfg.name);
                    let mut d = ConnDialog::new(cfg, pw, true);
                    d.ssh_secret = ssh;
                    self.dialog = Some(d);
                    self.editing_conn = None;
                }
            }
            Action::DeleteConn(id) => {
                self.connections.retain(|c| c.id != id);
                self.store.save_connections(&self.connections);
                self.store.forget_password(&id);
                self.store.forget_password(&databug_core::SshTunnel::secret_id(&id));
                let ids: Vec<String> = self.catalogs.keys().filter(|k| ConnectionConfig::base_id(k) == id).cloned().collect();
                for k in ids {
                    self.store.delete_catalog(&k);
                    self.catalogs.remove(&k);
                }
                self.meta.retain(|k, _| ConnectionConfig::base_id(k) != id);
                self.meta_state.retain(|k, _| ConnectionConfig::base_id(k) != id);
                self.tabs.retain(|t| ConnectionConfig::base_id(&t.conn_id) != id);
                self.editors.retain(|e| ConnectionConfig::base_id(&e.conn_id) != id);
                self.editors_dirty.get_or_insert_with(Instant::now);
                self.databases.remove(&id);
                self.disconnected.remove(&id);
                self.failed.remove(&id);
                for pr in self.projects.iter_mut() {
                    pr.connections.retain(|c| *c != id);
                }
                self.store.save_projects(&self.projects);
                self.rebuild_virtuals();
                self.active = self.active.min(self.tabs.len().saturating_sub(1));
            }
            Action::Copy(s) => {
                ctx.copy_text(s);
                self.toast("Copied");
            }
            Action::Insert(s) => {
                if let Some(t) = self.tabs.get_mut(self.active) {
                    t.editor.insert(&s);
                }
            }
            Action::AddFromAws => {
                let region = std::env::var("AWS_REGION").or_else(|_| std::env::var("AWS_DEFAULT_REGION")).ok().or_else(|| self.rt.block_on(databug_drivers::profile_region("")));
                self.aws_add = Some(crate::aws_discovery::AwsDiscovery::new(region));
            }
            Action::NewConnection => {
                let kind = databug_drivers::available().first().copied().unwrap_or(DbKind::Postgres);
                self.dialog = Some(ConnDialog::new(ConnectionConfig::new(kind), String::new(), true));
                self.editing_conn = None;
            }
            Action::EditTable(id, schema, table) => {
                let Some(cfg) = self.conn(&id).cloned() else { return };
                let Some(cat) = self.catalog(&id) else { return };
                let names: Vec<String> = cat.schema(&schema).map(|s| s.tables.iter().filter(|t| t.kind == ObjectKind::Table).map(|t| t.name.clone()).collect()).unwrap_or_default();
                match cat.find_table(Some(&schema), &table).cloned() {
                    Some(t) => self.table_editor = Some(TableEditor::new(id, schema, cfg.kind.dialect(), Some(t), names)),
                    None => self.toast(format!("{table} isn't in the loaded schema; refresh and try again")),
                }
            }
            Action::NewTable(id, schema) => {
                let Some(cfg) = self.conn(&id).cloned() else { return };
                let names: Vec<String> = self.catalog(&id).and_then(|c| c.schema(&schema)).map(|s| s.tables.iter().filter(|t| t.kind == ObjectKind::Table).map(|t| t.name.clone()).collect()).unwrap_or_default();
                self.table_editor = Some(TableEditor::new(id, schema, cfg.kind.dialect(), None, names));
            }
            Action::EditObject(id, schema, r) => {
                let name = r.name.clone();
                self.request_sources(&id, &schema, vec![r], SourcePurpose::Edit { conn_id: id.clone() }, ctx);
                self.toast(format!("Loading the definition of {name}…"));
            }
            Action::Drop(id, schema, refs) => {
                let Some(cfg) = self.conn(&id).cloned() else { return };
                if cfg.read_only {
                    self.toast(format!("{} is read-only", cfg.name));
                    return;
                }
                let d = cfg.kind.dialect();
                let tables: Vec<databug_core::TableInfo> = self.catalog(&id).and_then(|c| c.schema(&schema)).map(|s| s.tables.clone()).unwrap_or_default();
                // tables in an order foreign keys between them allow
                let table_names: Vec<String> = refs.iter().filter(|r| r.kind == ObjectKind::Table).map(|r| r.name.clone()).collect();
                let ordered = databug_sql::drop::order_for_drop(&table_names, &schema, &tables);
                let mut objs: Vec<databug_core::DbObject> = refs.iter().map(|r| databug_core::DbObject { name: r.name.clone(), kind: r.kind, detail: r.detail.clone(), ident: r.ident.clone(), table: r.table.clone() }).collect();
                objs.sort_by_key(|o| if o.kind == ObjectKind::Table { ordered.iter().position(|n| *n == o.name).unwrap_or(0) } else { 0 });
                let references = databug_sql::drop::outside_references(&table_names, &schema, &tables);
                self.drop = Some(DropDialog::new(id, cfg.name.clone(), cfg.production, d, schema, DropTarget::Objects(objs), references));
            }
            Action::NewAssembly(id) | Action::AssemblyProperties(id, _) if self.conn(&id).is_some_and(|c| c.read_only) => {
                let name = self.conn(&id).map(|c| c.name.clone()).unwrap_or_default();
                self.toast(format!("{name} is read-only"));
            }
            Action::NewAssembly(id) => {
                let Some(cfg) = self.conn(&id).cloned() else { return };
                self.assembly = Some(AssemblyDialog::new_assembly(id, cfg.name.clone()));
            }
            Action::AssemblyProperties(id, o) => {
                let Some(cfg) = self.conn(&id).cloned() else { return };
                self.assembly = Some(AssemblyDialog::properties(id, cfg.name.clone(), o.name.clone(), &o.detail, o.ident.clone(), o.table.clone().unwrap_or_default()));
            }
            Action::DropSchema(id, schema) => {
                let Some(cfg) = self.conn(&id).cloned() else { return };
                if cfg.read_only {
                    self.toast(format!("{} is read-only", cfg.name));
                    return;
                }
                self.drop = Some(DropDialog::new(id, cfg.name.clone(), cfg.production, cfg.kind.dialect(), schema, DropTarget::Schema, Vec::new()));
            }
            Action::ErDiagram(id, schema) => {
                let Some(s) = self.catalog(&id).and_then(|c| c.schema(&schema)).cloned() else {
                    self.toast("Load the schema first");
                    return;
                };
                let title = format!("ER · {}", schema);
                self.open_tool(&id, title, Tool::Er(ErView::new(id.clone(), &s)));
            }
            Action::UsersAndRoles(id) => {
                // one tool tab per database: switch to it if it's open
                if let Some(i) = self.tabs.iter().position(|t| matches!(&t.tool, Some(Tool::Roles(v)) if v.conn_id == id)) {
                    self.active = i;
                    return;
                }
                let Some(cfg) = self.conn(&id).cloned() else { return };
                let pw = self.store.password(ConnectionConfig::base_id(&cfg.id));
                let ssh = cfg.ssh.as_ref().and_then(|_| self.store.password(&databug_core::SshTunnel::secret_id(&cfg.id)));
                let mut view = crate::roles_view::RolesView::new(cfg, pw, ssh, self.rt.handle().clone());
                view.load(ctx);
                self.open_tool(&id, "Users and roles".into(), Tool::Roles(Box::new(view)));
            }
            Action::Compare(id, schema) => {
                // default target: another connection of the same kind, else the same connection
                let kind = self.conn(&id).map(|c| c.kind);
                let other = self.connections.iter().find(|c| c.id != id && Some(c.kind) == kind).map(|c| c.id.clone()).unwrap_or_else(|| id.clone());
                let other_schema = self.catalog(&other).map(|c| c.default_schema.clone()).unwrap_or_else(|| schema.clone());
                self.open_tool(&id, "Schema compare".into(), Tool::Compare(Box::new(CompareView::new((id.clone(), schema), (other, other_schema)))));
            }
            Action::ImportCsv(id, schema, table) => {
                let Some(cfg) = self.conn(&id).cloned() else { return };
                let Some(path) = rfd::FileDialog::new().add_filter("CSV", &["csv", "tsv", "txt"]).add_filter("All files", &["*"]).pick_file() else { return };
                let tables = self.catalog(&id).and_then(|c| c.schema(&schema)).map(|s| s.tables.clone()).unwrap_or_default();
                self.csv = Some(CsvImport::new(id, schema, cfg.kind, path, tables, table));
            }
            Action::RestoreDump(id) => {
                let Some(cfg) = self.conn(&id).cloned() else { return };
                let db = cfg.effective_database();
                let Some(exe) = crate::restore::pg_restore_path() else {
                    self.restore = Some(RestoreDialog::new(id, cfg.name, db, cfg.production, std::path::PathBuf::new(), Err(crate::restore::INSTALL_HINT.into())));
                    return;
                };
                let Some(path) = rfd::FileDialog::new().add_filter("pg_dump custom format", &["dump", "backup", "pgdump", "bak"]).add_filter("All files", &["*"]).pick_file() else { return };
                let toc = match crate::restore::is_custom_dump(&path) {
                    Ok(true) => crate::restore::list(&exe, &path),
                    Ok(false) => Err("This isn't a custom-format dump (pg_dump -Fc). A plain .sql dump is a script: open it with File → Open .sql in a query console and run it.".into()),
                    Err(e) => Err(format!("Couldn't read the file: {e}")),
                };
                self.restore = Some(RestoreDialog::new(id, cfg.name, db, cfg.production, path, toc));
            }
            Action::Rename(id, schema, target) => {
                self.rename = Some(RenameDialog::new(id, schema, target, None));
            }
        }
    }

    /// Test fixture for `--screenshot` only: a SQLite store database in the
    /// data directory. Not offered in the UI.
    /// Run one statement in a console for this connection and show its
    /// results, without adding the SQL to the editor (explorer double-clicks).
    fn run_quietly(&mut self, conn_id: &str, stmt: String, ctx: &egui::Context) {
        let ti = match self.tabs.get(self.active).filter(|t| t.conn_id == conn_id && t.running.is_none() && t.tool.is_none()) {
            Some(_) => self.active,
            None => match self.tabs.iter().position(|t| t.conn_id == conn_id && t.running.is_none() && t.tool.is_none()) {
                Some(i) => i,
                None => self.open_console(conn_id, None, ctx),
            },
        };
        self.active = ti;
        let tab_id = self.tabs[ti].id;
        // an empty range: nothing in the editor to highlight while it runs
        self.check_and_dispatch(tab_id, vec![(stmt, 0..0)], None, None, ctx);
    }

    fn open_sample(&mut self, ctx: &egui::Context) {
        let path = self.store.data_dir().join("sample-store.db");
        if !path.exists() {
            let mut cfg = ConnectionConfig::new(DbKind::Sqlite);
            cfg.path = path.display().to_string();
            let res: anyhow::Result<()> = self.rt.block_on(async {
                let mut c = databug_drivers::connect(&cfg, None).await?;
                let sink: databug_drivers::Sink = std::sync::Arc::new(|_| {});
                let sql = include_str!("../assets/sample.sql");
                for r in split_statements(sql, Dialect::Sqlite) {
                    c.execute(&sql[r], &ExecOptions::default(), &sink).await?;
                }
                Ok(())
            });
            if let Err(e) = res {
                let _ = std::fs::remove_file(&path);
                self.toast(format!("Couldn't create the sample database: {e:#}"));
                return;
            }
        }
        let path_s = path.display().to_string();
        let id = match self.connections.iter().find(|c| c.kind == DbKind::Sqlite && c.path == path_s) {
            Some(c) => c.id.clone(),
            None => {
                let mut cfg = ConnectionConfig::new(DbKind::Sqlite);
                cfg.name = "Store".into();
                cfg.path = path_s;
                cfg.color = [95, 184, 101];
                let id = cfg.id.clone();
                self.connections.push(cfg);
                self.store.save_connections(&self.connections);
                id
            }
        };
        self.open_console(&id, Some(DEMO_SQL.into()), ctx);
    }


    // ---------- schema-changing work ----------

    fn refresh_after_ddl(&mut self, conn_id: &str) {
        let ctx = self.ctx.clone();
        self.refresh_catalog(conn_id, &ctx);
    }

    fn ensure_meta(&mut self, conn_id: &str, ctx: &egui::Context) -> bool {
        let Some(cfg) = self.conn(conn_id).cloned() else { return false };
        if !self.meta.contains_key(conn_id) {
            let sid = META_BIT | self.id();
            let s = self.spawn_session(sid, &cfg, ctx);
            self.meta.insert(conn_id.to_string(), s);
        }
        true
    }

    fn request_sources(&mut self, conn_id: &str, schema: &str, items: Vec<SourceRef>, purpose: SourcePurpose, ctx: &egui::Context) -> u64 {
        let req = self.id();
        if self.ensure_meta(conn_id, ctx) {
            self.meta[conn_id].send(Cmd::Sources { req, schema: schema.to_string(), items });
            self.pending_sources.insert(req, purpose);
        }
        req
    }

    /// Put a script in a console for this connection and run it.
    fn run_in_console(&mut self, conn_id: &str, script: String, refresh: bool, toast: Option<String>, ctx: &egui::Context) {
        let Some(cfg) = self.conn(conn_id).cloned() else { return };
        let d = cfg.kind.dialect();
        let ti = match self.tabs.get(self.active).filter(|t| t.conn_id == conn_id && t.running.is_none() && t.tool.is_none()) {
            Some(_) => self.active,
            None => self.open_console(conn_id, None, ctx),
        };
        let tab = &mut self.tabs[ti];
        let mut text = tab.editor.text.trim_end().to_string();
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        let base = text.len();
        text.push_str(&script);
        tab.editor.set_text(text);
        let stmts: Vec<(String, Range<usize>)> = split_statements(&script, d).into_iter().map(|r| (script[r.clone()].to_string(), base + r.start..base + r.end)).collect();
        if stmts.is_empty() {
            return;
        }
        tab.after_job = Some((refresh, toast));
        let tab_id = tab.id;
        self.active = ti;
        self.check_and_dispatch(tab_id, stmts, None, None, ctx);
    }

    /// Run a confirmed Drop… in a query console of its own, so the statements
    /// and their result stay on record in its output. The dialog was the
    /// confirmation; the run doesn't ask again.
    fn run_drop(&mut self, dd: DropDialog, ctx: &egui::Context) {
        let what = dd.what();
        let verb = dd.verb();
        let script = format!("-- {verb} {what}\n{}", dd.script());
        let ti = self.open_console(&dd.conn_id, Some(script.clone()), ctx);
        let tab = &mut self.tabs[ti];
        tab.title = format!("{verb} {what}");
        tab.editor.select(0..0);
        let stmts: Vec<(String, Range<usize>)> = split_statements(&script, dd.dialect).into_iter().map(|r| (script[r.clone()].to_string(), r)).filter(|(s, _)| !s.trim_start().starts_with("--") || s.lines().any(|l| !l.trim_start().starts_with("--") && !l.trim().is_empty())).collect();
        if stmts.is_empty() {
            return;
        }
        tab.after_job = Some((true, Some(format!("{} {what}", dd.verb_past()))));
        self.active = ti;
        self.dispatch(ti, stmts, None, None, ctx);
    }

    /// Run an assembly dialog's statements in a query console of their own;
    /// the explorer reloads afterwards.
    fn run_assembly(&mut self, ad: AssemblyDialog, ctx: &egui::Context) {
        let title = ad.title();
        let script = ad.script();
        let ti = self.open_console(&ad.conn_id, Some(script.clone()), ctx);
        let tab = &mut self.tabs[ti];
        tab.title = title.clone();
        tab.editor.select(0..0);
        let stmts: Vec<(String, Range<usize>)> = split_statements(&script, Dialect::MsSql).into_iter().map(|r| (script[r.clone()].to_string(), r)).filter(|(s, _)| !s.trim().is_empty()).collect();
        if stmts.is_empty() {
            return;
        }
        let done = if ad.is_new() { format!("Created assembly {}", ad.name.trim()) } else { format!("Saved {}", ad.name) };
        tab.after_job = Some((true, Some(done)));
        self.active = ti;
        self.dispatch(ti, stmts, None, None, ctx);
    }

    fn open_script(&mut self, conn_id: &str, title: &str, script: String, ctx: &egui::Context) {
        let ti = self.open_console(conn_id, Some(script), ctx);
        self.tabs[ti].title = title.to_string();
        self.tabs[ti].editor.select(0..0);
    }

    fn sources_arrived(&mut self, req: u64, results: Vec<(SourceRef, Result<String, String>)>, ctx: &egui::Context) {
        let Some(purpose) = self.pending_sources.remove(&req) else { return };
        match purpose {
            SourcePurpose::Edit { conn_id } => {
                for (r, res) in results {
                    match res {
                        Ok(text) => {
                            self.open_script(&conn_id, &r.name, text, ctx);
                            self.toast(format!("Editing {} {} — run it with Ctrl/⌘ + Shift + Enter to save", r.kind.label(), r.name));
                        }
                        Err(e) => self.toast(format!("Couldn't load {}: {e}", r.name)),
                    }
                }
            }
            SourcePurpose::Compare { tab_id, side } => {
                let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) else { return };
                let Some(Tool::Compare(cv)) = tab.tool.as_mut() else { return };
                let (src_schema, dst_schema) = (cv.left.1.clone(), cv.right.1.clone());
                let src_d = self.connections.iter().find(|c| c.id == cv.left.0).map(|c| c.kind.dialect()).unwrap_or(Dialect::Postgres);
                for (r, res) in results {
                    let Ok(mut text) = res else { continue };
                    if side == 0 && src_schema != dst_schema {
                        // point the definition at the target schema
                        text = text.replace(&format!("{}.", src_d.quote_ident(&src_schema)), &format!("{}.", src_d.quote_ident(&dst_schema)));
                    }
                    let key = databug_sql::diff::source_key(r.kind, &r.name, &r.detail);
                    if side == 0 {
                        cv.src_sources.insert(key, text);
                    } else {
                        cv.dst_sources.insert(key, text);
                    }
                }
                cv.pending.remove(&req);
            }
            SourcePurpose::Rename { conn_id, schema, target, new_name, mut script } => {
                let d = self.conn(&conn_id).map(|c| c.kind.dialect()).unwrap_or(Dialect::Postgres);
                let catalog = self.catalog(&conn_id).cloned();
                let mut changed = Vec::new();
                for (r, res) in results {
                    let Ok(text) = res else { continue };
                    let (new_text, n) = rename_references(&text, d, &target, &new_name, catalog.as_ref());
                    if n > 0 {
                        changed.push(r.name.clone());
                        script.push_str(&format!("\n-- {} {} ({} reference{})\n", r.kind.label(), r.name, n, if n == 1 { "" } else { "s" }));
                        script.push_str(new_text.trim_end());
                        script.push('\n');
                    }
                }
                let title = format!("Rename {}", target.current_name());
                self.open_script(&conn_id, &title, script, ctx);
                self.toast(if changed.is_empty() { "Review the rename script, then run it with Ctrl/⌘ + Shift + Enter".to_string() } else { format!("Also updates {} — review, then run with Ctrl/⌘ + Shift + Enter", changed.join(", ")) });
                let _ = schema;
            }
            SourcePurpose::Search { conn_id, schema, generation } => {
                let Some(ds) = self.db_search.as_mut().filter(|d| d.generation == generation) else { return };
                ds.pending.remove(&req);
                let re = search_regex(&ds.query, ds.case);
                let Some(re) = re else { return };
                for (r, res) in results {
                    let Ok(text) = res else { continue };
                    let mut lines = 0;
                    for (ln, line) in text.lines().enumerate() {
                        if re.is_match(line) {
                            lines += 1;
                            if lines > 3 {
                                break;
                            }
                            let obj = DbObject { name: r.name.clone(), kind: r.kind, detail: r.detail.clone(), ident: r.ident.clone(), table: r.table.clone() };
                            ds.hits.push(Hit { conn_id: conn_id.clone(), schema: schema.clone(), kind: Some(r.kind), name: r.name.clone(), table: None, context: format!("line {}: {}", ln + 1, one_line(line, 120)), object: Some(obj), in_definition: true });
                        }
                    }
                }
            }
        }
    }

    // ---------- updates ----------

    fn check_updates(&mut self, manual: bool) {
        if self.updates.checking {
            return;
        }
        self.updates.checking = true;
        let tx = self.updates.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn_blocking(move || {
            let result = crate::update::check();
            let _ = tx.send(UpdateMsg::Checked { result, manual });
            ctx.request_repaint();
        });
    }

    fn poll_updates(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.updates.rx.try_recv() {
            match m {
                UpdateMsg::Checked { result, manual } => {
                    self.updates.checking = false;
                    self.settings.last_update_check = now_secs();
                    self.store.save_settings(&self.settings);
                    match result {
                        Ok(Some(r)) => {
                            let skipped = self.settings.skipped_version.as_deref() == Some(r.tag.as_str());
                            if manual || !skipped {
                                if manual {
                                    self.updates.window = true;
                                } else if self.updates.available.as_ref().map(|a| a.tag != r.tag).unwrap_or(true) {
                                    self.toast(format!("DataBug {} is available. Click “Update” in the toolbar when you're ready.", r.version_string()));
                                }
                                self.updates.available = Some(r);
                            }
                        }
                        Ok(None) => {
                            self.updates.available = None;
                            if manual {
                                self.toast(format!("You're up to date (DataBug {})", crate::update::current_version()));
                            }
                        }
                        Err(e) => {
                            if manual {
                                self.toast(format!("Couldn't check for updates: {e}"));
                            }
                        }
                    }
                }
                UpdateMsg::Progress(t, frac) => {
                    self.updates.busy = Some(t);
                    self.updates.busy_frac = frac;
                }
                UpdateMsg::Finished(Ok(())) => {
                    self.updates.busy = Some("Restarting…".into());
                    self.updates.busy_frac = None;
                    // sign out of every database before this version quits
                    self.disconnect_all();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                UpdateMsg::Finished(Err(e)) => {
                    self.updates.busy = None;
                    self.updates.error = Some(e);
                }
            }
        }
    }

    fn start_update(&mut self) {
        let Some(r) = self.updates.available.clone() else { return };
        self.updates.error = None;
        self.updates.busy = Some("Starting…".into());
        self.updates.busy_frac = None;
        let tx = self.updates.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn_blocking(move || {
            let p = {
                let tx = tx.clone();
                let ctx = ctx.clone();
                move |s: &str, frac: Option<f32>| {
                    let _ = tx.send(UpdateMsg::Progress(s.to_string(), frac));
                    ctx.request_repaint();
                }
            };
            let res = crate::update::install(&r, &p).map(|_| ());
            let _ = tx.send(UpdateMsg::Finished(res));
            ctx.request_repaint();
        });
    }

    fn update_window(&mut self, ctx: &egui::Context, p: &Palette) {
        if !self.updates.window {
            return;
        }
        let Some(r) = self.updates.available.clone() else {
            self.updates.window = false;
            return;
        };
        let kind = crate::update::install_kind();
        let busy_work = self.tabs.iter().any(|t| t.running.is_some() || t.in_tx);
        let mut open = true;
        let mut action = 0;
        egui::Window::new(RichText::new("Update available").font(bold(15.0)))
            .id(egui::Id::new("update"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([520.0, 380.0])
            .anchor(egui::Align2::CENTER_CENTER, [0.0, -30.0])
            .show(ctx, |ui| {
                ui.label(RichText::new(format!("DataBug {} is available", r.version_string())).font(bold(14.0)));
                ui.label(RichText::new(format!("You have {}. Your connections, settings and history are kept.", crate::update::current_version())).color(p.muted));
                ui.add_space(6.0);
                if !r.notes.trim().is_empty() {
                    ui.label(RichText::new("What's new").color(p.muted));
                    egui::Frame::new().fill(p.raised).corner_radius(CornerRadius::same(6)).inner_margin(Margin::same(8)).show(ui, |ui| {
                        egui::ScrollArea::vertical().drag_to_scroll(false).max_height(200.0).auto_shrink([false, true]).show(ui, |ui| {
                            ui.label(RichText::new(r.notes.chars().take(6000).collect::<String>()).size(12.0));
                        });
                    });
                    ui.add_space(6.0);
                }
                if let crate::update::InstallKind::Manual(why) = &kind {
                    ui.label(RichText::new(why).color(p.warning));
                }
                if busy_work && !matches!(kind, crate::update::InstallKind::Manual(_)) {
                    ui.label(RichText::new("A query is running or a transaction is open. Updating restarts DataBug, which cancels it (open transactions are rolled back).").color(p.warning));
                }
                if let Some(e) = &self.updates.error {
                    crate::theme::error_text(ui, p, e, 13.0);
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if let Some(b) = &self.updates.busy {
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.add(egui::Spinner::new().size(14.0));
                                ui.label(RichText::new(b).color(p.accent));
                            });
                            // the download's progress; a pulsing bar for the steps after it
                            let bar = match self.updates.busy_frac {
                                Some(f) => egui::ProgressBar::new(f).show_percentage(),
                                None => egui::ProgressBar::new(1.0).animate(true),
                            };
                            ui.add(bar.desired_width(ui.available_width().min(460.0)).fill(p.accent));
                            ui.label(RichText::new("DataBug closes and reopens by itself when the update is installed.").size(11.5).color(p.faint));
                        });
                        return;
                    }
                    let can = !matches!(kind, crate::update::InstallKind::Manual(_));
                    if ui.add_enabled(can, egui::Button::new(RichText::new("Update and restart").color(Color32::WHITE)).fill(p.accent)).on_hover_text("Download, verify against the release's checksums, install, and reopen DataBug").clicked() {
                        action = 1;
                    }
                    if ui.button("View release").clicked() {
                        action = 2;
                    }
                    if ui.button("Skip this version").on_hover_text("Don't remind me about this version").clicked() {
                        action = 3;
                    }
                    if ui.button("Later").clicked() {
                        action = 4;
                    }
                });
            });
        match action {
            1 => self.start_update(),
            2 => crate::update::open_page(&r.page),
            3 => {
                self.settings.skipped_version = Some(r.tag.clone());
                self.store.save_settings(&self.settings);
                self.updates.available = None;
                self.updates.window = false;
            }
            4 => self.updates.window = false,
            _ => {}
        }
        if !open && self.updates.busy.is_none() {
            self.updates.window = false;
        }
    }

    // ---------- find in database ----------

    fn open_db_search(&mut self, query: Option<String>) {
        let conn_id = self.tabs.get(self.active).map(|t| t.conn_id.clone()).or_else(|| self.visible_connections().first().map(|c| c.id.clone())).unwrap_or_default();
        match self.db_search.as_mut() {
            Some(ds) => {
                if let Some(q) = query {
                    ds.query = q;
                }
                ds.focus = true;
            }
            None => {
                self.db_search = Some(DbSearch {
                    query: query.unwrap_or_default(),
                    all_connections: false,
                    conn_id,
                    names: true,
                    columns: true,
                    definitions: false,
                    case: false,
                    hits: Vec::new(),
                    pending: HashSet::new(),
                    generation: 0,
                    searched: false,
                    focus: true,
                    filter_kind: None,
                });
            }
        }
        let run = self.db_search.as_ref().map(|d| !d.query.trim().is_empty()).unwrap_or(false);
        if run {
            let ctx = self.ctx.clone();
            self.run_db_search(&ctx);
        }
    }

    /// Connection ids a search covers: one connection (with its extra
    /// databases) or every connection in the current project.
    fn search_scope(&self) -> Vec<String> {
        let Some(ds) = &self.db_search else { return vec![] };
        let bases: Vec<String> = if ds.all_connections { self.visible_connections().iter().map(|c| c.id.clone()).collect() } else { vec![ConnectionConfig::base_id(&ds.conn_id).to_string()] };
        let mut out = Vec::new();
        for b in bases {
            out.push(b.clone());
            for v in self.virtuals.iter().filter(|v| ConnectionConfig::base_id(&v.id) == b) {
                out.push(v.id.clone());
            }
        }
        out
    }

    fn run_db_search(&mut self, ctx: &egui::Context) {
        let scope = self.search_scope();
        for id in &scope {
            if !self.catalogs.contains_key(id) && !self.disconnected.contains(ConnectionConfig::base_id(id)) && !self.is_failed(id) {
                self.refresh_catalog(id, ctx);
            }
        }
        let gen = self.id();
        let Some(ds) = self.db_search.as_mut() else { return };
        ds.generation = gen;
        ds.hits.clear();
        ds.pending.clear();
        ds.searched = true;
        let Some(re) = search_regex(&ds.query, ds.case) else { return };
        let mut requests: Vec<(String, String, Vec<SourceRef>)> = Vec::new();
        for id in &scope {
            let Some(cat) = self.catalogs.get(id).map(|e| &e.catalog) else { continue };
            for sch in &cat.schemas {
                if ds.names {
                    for t in &sch.tables {
                        if re.is_match(&t.name) {
                            ds.hits.push(Hit { conn_id: id.clone(), schema: sch.name.clone(), kind: Some(t.kind), name: t.name.clone(), table: None, context: format!("{} columns", t.columns.len()), object: None, in_definition: false });
                        }
                    }
                    for o in &sch.objects {
                        if re.is_match(&o.name) {
                            ds.hits.push(Hit { conn_id: id.clone(), schema: sch.name.clone(), kind: Some(o.kind), name: o.name.clone(), table: o.table.clone(), context: o.detail.clone(), object: Some(o.clone()), in_definition: false });
                        }
                    }
                }
                if ds.columns {
                    for t in &sch.tables {
                        for c in t.columns.iter().filter(|c| re.is_match(&c.name)) {
                            ds.hits.push(Hit { conn_id: id.clone(), schema: sch.name.clone(), kind: None, name: c.name.clone(), table: Some(t.name.clone()), context: c.data_type.clone(), object: None, in_definition: false });
                        }
                    }
                }
                if ds.definitions {
                    let mut items: Vec<SourceRef> = sch.tables.iter().filter(|t| matches!(t.kind, ObjectKind::View | ObjectKind::MaterializedView)).map(|t| SourceRef::relation(&t.name, t.kind)).collect();
                    items.extend(sch.objects.iter().filter(|o| matches!(o.kind, ObjectKind::Procedure | ObjectKind::Function | ObjectKind::TableFunction | ObjectKind::Trigger | ObjectKind::Event)).map(SourceRef::from_object));
                    if !items.is_empty() {
                        requests.push((id.clone(), sch.name.clone(), items));
                    }
                }
            }
        }
        for (id, schema, items) in requests {
            let req = self.request_sources(&id, &schema, items, SourcePurpose::Search { conn_id: id.clone(), schema: schema.clone(), generation: gen }, ctx);
            if let Some(ds) = self.db_search.as_mut() {
                ds.pending.insert(req);
            }
        }
    }

    /// A query that counts matching rows in every text column of every table
    /// in the searched connection's visible schemas.
    fn data_search_script(&self, conn_id: &str, query: &str) -> Option<String> {
        let cfg = self.conn(conn_id)?;
        let d = cfg.kind.dialect();
        // DynamoDB: a LIKE over every table would scan, and bill, all of them
        if matches!(d, Dialect::Mongo | Dialect::Redis | Dialect::PartiQl | Dialect::Athena) {
            return None;
        }
        let cat = self.catalog(conn_id)?;
        let pat = d.quote_literal(&format!("%{query}%"));
        let texty = |t: &str| {
            let t = t.to_ascii_lowercase();
            ["char", "text", "clob", "string", "citext", "uuid", "json", "xml", "name"].iter().any(|k| t.contains(k))
        };
        let mut parts = Vec::new();
        for sch in cat.schemas.iter().filter(|s| cfg.schema_visible(&s.name) || cat.schemas.len() == 1) {
            for t in sch.tables.iter().filter(|t| t.kind == ObjectKind::Table) {
                let cols: Vec<String> = t
                    .columns
                    .iter()
                    .filter(|c| texty(&c.data_type))
                    .map(|c| {
                        let q = d.quote_ident(&c.name);
                        match d {
                            Dialect::Postgres => format!("{q}::text ILIKE {pat}"),
                            Dialect::MsSql => format!("CAST({q} AS nvarchar(max)) LIKE {pat}"),
                            _ => format!("{q} LIKE {pat}"),
                        }
                    })
                    .collect();
                if cols.is_empty() {
                    continue;
                }
                let label = d.quote_literal(&format!("{}.{}", sch.name, t.name));
                parts.push(format!("SELECT {label} AS table_name, COUNT(*) AS matches FROM {} WHERE {}", databug_sql::ddl::qualified(d, &sch.name, &t.name), cols.join(" OR ")));
                if parts.len() >= 300 {
                    break;
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(format!(
            "-- Rows containing “{}” in text columns ({} tables)\nSELECT * FROM (\n{}\n) found\nWHERE matches > 0\nORDER BY matches DESC;",
            query.replace('\n', " "),
            parts.len(),
            parts.join("\nUNION ALL\n")
        ))
    }

    fn db_search_window(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(ds) = self.db_search.as_mut() else { return };
        let mut open = true;
        let mut run = false;
        let mut data = false;
        let mut chosen: Option<usize> = None;
        let mut double: Option<usize> = None;
        let conns: Vec<(String, String)> = self.connections.iter().map(|c| (c.id.clone(), c.name.clone())).chain(self.virtuals.iter().map(|c| (c.id.clone(), c.name.clone()))).collect();
        egui::Window::new(RichText::new("Find in database").font(bold(14.0)))
            .id(egui::Id::new("db-search"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([560.0, 460.0])
            .default_pos(ctx.screen_rect().center() - egui::vec2(280.0, 260.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let w = ui.available_width() - 80.0;
                    let r = crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut ds.query).hint_text("Table, column, procedure or text in definitions"), w, crate::theme::FIELD_H);
                    if ds.focus {
                        r.request_focus();
                        ds.focus = false;
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        run = true;
                    }
                    if ui.add_enabled(!ds.query.trim().is_empty(), egui::Button::new("Search")).clicked() {
                        run = true;
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("In").color(p.muted));
                    let current = conns.iter().find(|c| c.0 == ds.conn_id).map(|c| c.1.clone()).unwrap_or_else(|| "—".into());
                    egui::ComboBox::from_id_salt("search-conn").selected_text(if ds.all_connections { "All connections".to_string() } else { current }).show_ui(ui, |ui| {
                        if ui.selectable_label(ds.all_connections, "All connections").clicked() {
                            ds.all_connections = true;
                        }
                        for (id, name) in &conns {
                            if ui.selectable_label(!ds.all_connections && ds.conn_id == *id, name).clicked() {
                                ds.conn_id = id.clone();
                                ds.all_connections = false;
                            }
                        }
                    });
                    ui.checkbox(&mut ds.names, "Object names");
                    ui.checkbox(&mut ds.columns, "Columns");
                    ui.checkbox(&mut ds.definitions, "Definitions").on_hover_text("Search the SQL of views, procedures, functions and triggers (fetched from the server)");
                    ui.checkbox(&mut ds.case, "Match case");
                });
                ui.horizontal(|ui| {
                    let can_data = !ds.all_connections && !ds.query.trim().is_empty();
                    if ui.add_enabled(can_data, egui::Button::new("Search table data…")).on_hover_text("Opens a query that counts rows containing the text in every text column of the connection's tables").clicked() {
                        data = true;
                    }
                    if !ds.pending.is_empty() {
                        ui.add(egui::Spinner::new().size(12.0));
                        ui.label(RichText::new("Searching definitions…").size(11.5).color(p.muted));
                    }
                });
                ui.separator();
                if ds.searched {
                    let n_def = ds.hits.iter().filter(|h| h.in_definition).count();
                    let n_col = ds.hits.iter().filter(|h| h.kind.is_none()).count();
                    let n_obj = ds.hits.len() - n_def - n_col;
                    ui.horizontal(|ui| {
                        let mut chip = |ui: &mut egui::Ui, k: Option<u8>, label: String| {
                            if ui.selectable_label(ds.filter_kind == k, label).clicked() {
                                ds.filter_kind = k;
                            }
                        };
                        chip(ui, None, format!("All {}", ds.hits.len()));
                        chip(ui, Some(0), format!("Objects {n_obj}"));
                        chip(ui, Some(1), format!("Columns {n_col}"));
                        chip(ui, Some(2), format!("Definitions {n_def}"));
                    });
                }
                let multi = ds.all_connections || conns.iter().filter(|c| ConnectionConfig::base_id(&c.0) == ConnectionConfig::base_id(&ds.conn_id)).count() > 1;
                let rows: Vec<usize> = (0..ds.hits.len())
                    .filter(|i| {
                        let h = &ds.hits[*i];
                        match ds.filter_kind {
                            None => true,
                            Some(0) => h.kind.is_some() && !h.in_definition,
                            Some(1) => h.kind.is_none(),
                            _ => h.in_definition,
                        }
                    })
                    .collect();
                if ds.searched && rows.is_empty() && ds.pending.is_empty() {
                    ui.label(RichText::new("No matches").color(p.faint));
                }
                egui::ScrollArea::vertical().drag_to_scroll(false).auto_shrink([false, false]).show_rows(ui, 34.0, rows.len(), |ui, range| {
                    for &i in &rows[range] {
                        let h = &ds.hits[i];
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), Sense::click());
                        if resp.hovered() {
                            ui.painter().rect_filled(rect, CornerRadius::same(5), p.hover);
                        }
                        let icon = egui::Rect::from_center_size(egui::pos2(rect.left() + 14.0, rect.center().y), egui::vec2(15.0, 15.0));
                        match h.kind {
                            Some(k) => crate::icons::paint_kind(ui.painter(), icon, k, p),
                            None => crate::icons::paint_column(ui.painter(), icon, false, false, p),
                        }
                        let title = match (&h.table, h.kind) {
                            (Some(t), None) => format!("{t}.{}", h.name),
                            _ => h.name.clone(),
                        };
                        let what = match h.kind {
                            Some(k) if h.in_definition => format!("{} definition", k.label()),
                            Some(k) => k.label().to_string(),
                            None => "column".to_string(),
                        };
                        let conn = conns.iter().find(|c| c.0 == h.conn_id).map(|c| c.1.as_str()).unwrap_or("");
                        let where_ = if multi { format!("{conn} · {}", h.schema) } else { h.schema.clone() };
                        ui.painter().text(egui::pos2(rect.left() + 30.0, rect.top() + 10.0), egui::Align2::LEFT_CENTER, title, bold(12.5), p.text);
                        ui.painter().text(egui::pos2(rect.right() - 8.0, rect.top() + 10.0), egui::Align2::RIGHT_CENTER, format!("{what} · {where_}"), FontId::proportional(11.0), p.faint);
                        ui.painter().text(egui::pos2(rect.left() + 30.0, rect.top() + 25.0), egui::Align2::LEFT_CENTER, one_line(&h.context, ((rect.width() - 40.0) / 6.8).max(10.0) as usize), FontId::monospace(11.0), p.muted);
                        if resp.clicked() {
                            chosen = Some(i);
                        }
                        if resp.double_clicked() {
                            double = Some(i);
                        }
                        resp.on_hover_text("Click to show in the explorer · double-click to open");
                    }
                });
            });
        if !open {
            self.db_search = None;
            return;
        }
        if run {
            self.run_db_search(ctx);
        }
        if data {
            let (id, q) = (ds_conn(&self.db_search), self.db_search.as_ref().map(|d| d.query.clone()).unwrap_or_default());
            match self.data_search_script(&id, &q) {
                Some(script) => self.run_in_console(&id, script, false, None, ctx),
                None => self.toast("No tables with text columns to search (or the schema isn't loaded yet)"),
            }
        }
        if let Some(i) = chosen.or(double) {
            let Some(h) = self.db_search.as_ref().and_then(|d| d.hits.get(i)) else { return };
            let (conn, schema, kind, name, table, obj, def) = (h.conn_id.clone(), h.schema.clone(), h.kind, h.name.clone(), h.table.clone(), h.object.clone(), h.in_definition);
            let base = ConnectionConfig::base_id(&conn).to_string();
            self.disconnected.remove(&base);
            match (kind, &obj) {
                (None, _) => {
                    let t = table.clone().unwrap_or_default();
                    let tk = self.catalog(&conn).and_then(|c| c.find_table(Some(&schema), &t)).map(|t| t.kind).unwrap_or(ObjectKind::Table);
                    let key = format!("t:{conn}:{schema}:{t}");
                    self.explorer.open_key(key.clone());
                    self.explorer.reveal_object(&conn, &base, &schema, Some(tk), format!("{key}:col:{name}"));
                }
                (Some(k), None) => self.explorer.reveal_object(&conn, &base, &schema, Some(k), format!("t:{conn}:{schema}:{name}")),
                (Some(k), Some(o)) => {
                    let key = format!("o:{}:{}:{:?}:{}:{}:{}", conn, schema, o.kind, o.name, o.detail, o.table.as_deref().unwrap_or(""));
                    self.explorer.reveal_object(&conn, &base, &schema, Some(k), key);
                }
            }
            if double.is_some() {
                match (kind, obj) {
                    (Some(_), Some(o)) => self.apply(Action::EditObject(conn, schema, SourceRef::from_object(&o)), ctx),
                    (Some(k), None) if k.is_relation() => self.apply(Action::SelectTop(conn, schema, name), ctx),
                    (None, _) => self.apply(Action::SelectTop(conn, schema, table.unwrap_or_default()), ctx),
                    _ => {}
                }
                let _ = def;
            }
        }
    }

    // ---------- themes ----------

    fn theme_window(&mut self, ctx: &egui::Context, p: &Palette) {
        if !self.theme_editor {
            return;
        }
        let mut open = true;
        let key = self.settings.theme_key();
        egui::Window::new(RichText::new("Theme, fonts and colors").font(bold(14.0)))
            .id(egui::Id::new("theme-editor"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([420.0, 560.0])
            .show(ctx, |ui| {
                ui.label(RichText::new("Theme").color(p.muted));
                ui.horizontal_wrapped(|ui| {
                    for k in ThemeKind::ALL {
                        let pal = theme::palette(k, self.settings.custom_colors.get(&format!("{k:?}")).unwrap_or(&Default::default()));
                        let selected = self.settings.theme == k;
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(118.0, 54.0), Sense::click());
                        ui.painter().rect_filled(rect, CornerRadius::same(7), pal.canvas.to_opaque());
                        ui.painter().rect_filled(rect.shrink2(egui::vec2(8.0, 8.0)).translate(egui::vec2(0.0, 6.0)), CornerRadius::same(4), pal.island.to_opaque());
                        if k.animated() {
                            // a glowing dot marks the themes that move
                            let c = rect.right_top() + egui::vec2(-12.0, 10.0);
                            ui.painter().circle_filled(c, 5.0, pal.accent.gamma_multiply(0.3));
                            ui.painter().circle_filled(c, 2.5, pal.accent);
                        }
                        ui.painter().text(rect.left_top() + egui::vec2(10.0, 9.0), egui::Align2::LEFT_CENTER, k.label(), bold(11.5), pal.text);
                        for (i, c) in [pal.syn_keyword, pal.syn_string, pal.syn_function, pal.accent].iter().enumerate() {
                            ui.painter().rect_filled(egui::Rect::from_min_size(rect.left_top() + egui::vec2(14.0 + i as f32 * 22.0, 28.0), egui::vec2(16.0, 6.0)), CornerRadius::same(2), *c);
                        }
                        ui.painter().rect_filled(egui::Rect::from_min_size(rect.left_top() + egui::vec2(14.0, 38.0), egui::vec2(70.0, 4.0)), CornerRadius::same(2), pal.syn_ident);
                        ui.painter().rect_stroke(rect, CornerRadius::same(7), if selected { Stroke::new(2.0_f32, p.accent) } else { Stroke::new(1.0_f32, p.border) }, egui::StrokeKind::Inside);
                        if resp.clicked() {
                            self.settings.theme = k;
                            self.theme_dirty = true;
                        }
                    }
                });
                ui.add_space(6.0);
                self.font_settings(ui, p);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Customize “{}”", self.settings.theme.label())).font(bold(12.5)));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let customized = self.settings.custom_colors.get(&key).map(|m| !m.is_empty()).unwrap_or(false);
                        if ui.add_enabled(customized, egui::Button::new("Reset to theme")).clicked() {
                            self.settings.custom_colors.remove(&key);
                            self.theme_dirty = true;
                        }
                    });
                });
                ui.label(RichText::new("Changes apply instantly and are saved per theme.").size(11.0).color(p.faint));
                ui.separator();
                let base = *theme::preset(self.settings.theme);
                egui::ScrollArea::vertical().drag_to_scroll(false).auto_shrink([false, false]).show(ui, |ui| {
                    egui::Grid::new("colors").num_columns(3).spacing([10.0, 6.0]).show(ui, |ui| {
                        for (i, (k, label, get)) in theme::SLOTS.iter().enumerate() {
                            // a heading where the editor's colors start, and where the interface's do
                            let editor = k.starts_with("syn_");
                            if i == 0 || editor != theme::SLOTS[i - 1].0.starts_with("syn_") {
                                if i > 0 {
                                    ui.end_row();
                                }
                                ui.label(RichText::new(if editor { "Editor" } else { "Interface" }).font(bold(12.5)));
                                ui.end_row();
                            }
                            let mut cur = *p;
                            let c = *get(&mut cur);
                            // see-through panel colors show as their solid color
                            let [r, g, b, _] = c.to_srgba_unmultiplied();
                            let mut rgb = [r, g, b];
                            ui.label(*label);
                            if ui.color_edit_button_srgb(&mut rgb).changed() {
                                self.settings.custom_colors.entry(key.clone()).or_default().insert(k.to_string(), rgb);
                                self.theme_dirty = true;
                            }
                            let mut b = base;
                            let orig = *get(&mut b);
                            let changed = orig != c;
                            if ui.add_enabled(changed, egui::Button::new(RichText::new("↺").color(p.muted)).frame(false)).on_hover_text("Back to the theme's color").clicked() {
                                if let Some(m) = self.settings.custom_colors.get_mut(&key) {
                                    m.remove(*k);
                                }
                                self.theme_dirty = true;
                            }
                            ui.end_row();
                        }
                    });
                });
            });
        if !open {
            self.theme_editor = false;
        }
    }

    /// The font pickers: one for the interface, one for the editor and grid.
    fn font_settings(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let list = self
            .system_fonts
            .get_or_insert_with(|| {
                let cell = std::sync::Arc::new(std::sync::OnceLock::new());
                let (c, ctx) = (cell.clone(), ui.ctx().clone());
                std::thread::spawn(move || {
                    let _ = c.set(theme::system_fonts());
                    ctx.request_repaint();
                });
                cell
            })
            .clone();
        let installed = list.get();
        let mut changed = false;
        egui::Grid::new("fonts").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            for code in [false, true] {
                ui.label(if code { "Editor font" } else { "Interface font" });
                let (setting, default) = if code { (&mut self.settings.code_font, "JetBrains Mono") } else { (&mut self.settings.ui_font, "Inter") };
                let all = !code || self.all_code_fonts;
                egui::ComboBox::from_id_salt(("font", code)).width(220.0).height(360.0).selected_text(theme::font_label(setting, default)).show_ui(ui, |ui| {
                    changed |= ui.selectable_value(setting, String::new(), format!("{default} (default)")).changed();
                    for (value, label, mono) in theme::BUILT_IN_FONTS {
                        if (all || *mono) && value.trim_start_matches("builtin:") != default {
                            changed |= ui.selectable_value(setting, value.to_string(), *label).changed();
                        }
                    }
                    ui.separator();
                    match installed {
                        None => {
                            ui.label(RichText::new("Finding installed fonts…").color(p.faint));
                        }
                        Some(fonts) => {
                            for f in fonts.iter().filter(|f| all || f.mono) {
                                changed |= ui.selectable_value(setting, f.path.clone(), &f.name).changed();
                            }
                        }
                    }
                });
                ui.end_row();
            }
            ui.label("");
            theme::checkbox(ui, p, &mut self.all_code_fonts, "List every font for the editor, not just monospaced ones");
            ui.end_row();
            ui.label("Editor size");
            changed |= ui.add(egui::Slider::new(&mut self.settings.code_font_size, 10.0..=22.0).step_by(0.5).suffix(" pt")).changed();
            ui.end_row();
        });
        if changed {
            self.theme_dirty = true;
        }
    }

    fn start_compare(&mut self, tab_id: u64, ctx: &egui::Context) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else { return };
        let Some(Tool::Compare(cv)) = tab.tool.as_ref() else { return };
        let (l, r) = (cv.left.0.clone(), cv.right.0.clone());
        let gens = (self.catalogs.get(&l).map(|e| e.generation).unwrap_or(0), self.catalogs.get(&r).map(|e| e.generation).unwrap_or(0));
        self.refresh_catalog(&l, ctx);
        if r != l {
            self.refresh_catalog(&r, ctx);
        }
        if let Some(Tool::Compare(cv)) = self.tabs.iter_mut().find(|t| t.id == tab_id).and_then(|t| t.tool.as_mut()) {
            cv.wait_gens = gens;
            cv.phase = Phase::Catalogs;
            cv.status = "Loading both schemas…".into();
            cv.src_sources.clear();
            cv.dst_sources.clear();
            cv.pending.clear();
        }
    }

    fn poll_compare(&mut self, ctx: &egui::Context) {
        let ids: Vec<u64> = self.tabs.iter().filter(|t| matches!(&t.tool, Some(Tool::Compare(c)) if matches!(c.phase, Phase::Catalogs | Phase::Definitions))).map(|t| t.id).collect();
        for id in ids {
            let (phase, left, right, gens, with_defs, pending) = {
                let Some(Tool::Compare(cv)) = self.tabs.iter().find(|t| t.id == id).and_then(|t| t.tool.as_ref()) else { continue };
                (cv.phase, cv.left.clone(), cv.right.clone(), cv.wait_gens, cv.with_definitions, cv.pending.len())
            };
            let ready = |conn: &str, gen: u64| self.catalogs.get(conn).map(|e| !e.loading && (e.generation > gen || e.error.is_some())).unwrap_or(false);
            let same = left.0 == right.0;
            if phase == Phase::Catalogs {
                if !(ready(&left.0, gens.0) && (same || ready(&right.0, gens.1)) || same && ready(&left.0, gens.0)) {
                    continue;
                }
                if let Some(err) = self.catalogs.get(&left.0).and_then(|e| e.error.clone()).or_else(|| self.catalogs.get(&right.0).and_then(|e| e.error.clone())) {
                    if let Some(Tool::Compare(cv)) = self.tabs.iter_mut().find(|t| t.id == id).and_then(|t| t.tool.as_mut()) {
                        cv.phase = Phase::Idle;
                        cv.status = format!("Couldn't load a schema: {err}");
                    }
                    continue;
                }
                if with_defs {
                    let lreq = self.catalog(&left.0).map(|c| CompareView::definition_requests(c, &left.1)).unwrap_or_default();
                    let rreq = self.catalog(&right.0).map(|c| CompareView::definition_requests(c, &right.1)).unwrap_or_default();
                    let a = self.request_sources(&left.0, &left.1, lreq, SourcePurpose::Compare { tab_id: id, side: 0 }, ctx);
                    let b = self.request_sources(&right.0, &right.1, rreq, SourcePurpose::Compare { tab_id: id, side: 1 }, ctx);
                    if let Some(Tool::Compare(cv)) = self.tabs.iter_mut().find(|t| t.id == id).and_then(|t| t.tool.as_mut()) {
                        cv.pending.insert(a);
                        cv.pending.insert(b);
                        cv.phase = Phase::Definitions;
                        cv.status = "Fetching definitions…".into();
                    }
                    continue;
                }
            } else if pending > 0 {
                continue;
            }
            let src = self.catalog(&left.0).cloned().unwrap_or_default();
            let dst = self.catalog(&right.0).cloned().unwrap_or_default();
            let d = self.conn(&right.0).map(|c| c.kind.dialect()).unwrap_or(Dialect::Postgres);
            if let Some(Tool::Compare(cv)) = self.tabs.iter_mut().find(|t| t.id == id).and_then(|t| t.tool.as_mut()) {
                cv.finish(&src, &dst, d);
            }
        }
    }

    fn open_tool(&mut self, conn_id: &str, title: String, tool: Tool) {
        let id = self.id();
        let d = self.conn(conn_id).map(|c| c.kind.dialect()).unwrap_or(Dialect::Postgres);
        self.tabs.push(Tab {
            id,
            conn_id: conn_id.to_string(),
            title,
            editor: Editor::new(egui::Id::new(("editor", id)), String::new(), d),
            results: Vec::new(),
            bottom: BottomTab::Output,
            output: Vec::new(),
            plan: None,
            fix: None,
            running: None,
            manual_tx: false,
            in_tx: false,
            session: None,
            state: ConnState::Idle,
            caps: Capabilities::default(),
            tool: Some(tool),
            after_job: None,
            doc: 0,
            synced: 0,
            file_path: None,
            saved_version: None,
            param_values: HashMap::new(),
        });
        self.active = self.tabs.len() - 1;
    }

    fn apply_rename(&mut self, ctx: &egui::Context) {
        let Some(r) = self.rename.take() else { return };
        let Some(cfg) = self.conn(&r.conn_id).cloned() else { return };
        let d = cfg.kind.dialect();
        let new = r.new_name.trim().to_string();
        let catalog = self.catalog(&r.conn_id).cloned();
        if r.update_console || matches!(r.target, RenameTarget::Alias { .. }) {
            if let Some(tab) = r.from_tab.and_then(|id| self.tabs.iter_mut().find(|t| t.id == id)) {
                let (text, n) = rename_references(&tab.editor.text, d, &r.target, &new, catalog.as_ref());
                if n > 0 {
                    let cursor = tab.editor.cursor;
                    tab.editor.set_text(text);
                    tab.editor.select(cursor..cursor);
                }
                self.toast(format!("Renamed {n} reference{} in the query console", if n == 1 { "" } else { "s" }));
            }
        }
        if !r.rename_in_db || matches!(r.target, RenameTarget::Alias { .. }) {
            return;
        }
        let schema = match &r.target {
            RenameTarget::Table { schema: Some(s), .. } | RenameTarget::Column { schema: Some(s), .. } => s.clone(),
            _ => r.schema.clone(),
        };
        let stmt = match &r.target {
            RenameTarget::Table { name, .. } => databug_sql::ddl::rename_table(d, &schema, name, &new),
            RenameTarget::Column { table, column, .. } => {
                let def = catalog.as_ref().and_then(|c| c.find_table(Some(&schema), table)).and_then(|t| t.column(column)).cloned();
                databug_sql::ddl::rename_column(d, &schema, table, column, &new, def.as_ref())
            }
            RenameTarget::Alias { .. } => return,
        };
        let script = format!("-- Rename {} to {}\n{}", r.target.describe(), new, databug_sql::ddl::script(d, &[stmt]));
        let deps: Vec<SourceRef> = if r.update_dependents {
            catalog
                .as_ref()
                .and_then(|c| c.schema(&schema))
                .map(|s| {
                    let mut v: Vec<SourceRef> = s.tables.iter().filter(|t| matches!(t.kind, ObjectKind::View | ObjectKind::MaterializedView)).map(|t| SourceRef::relation(&t.name, t.kind)).collect();
                    v.extend(s.objects.iter().filter(|o| o.kind.has_source() && !o.kind.is_clr() && !matches!(o.kind, ObjectKind::Sequence | ObjectKind::Synonym | ObjectKind::Aggregate)).map(SourceRef::from_object));
                    v
                })
                .unwrap_or_default()
        } else {
            vec![]
        };
        if deps.is_empty() {
            let title = format!("Rename {}", r.target.current_name());
            self.open_script(&r.conn_id, &title, script, ctx);
            self.toast("Review the rename script, then run it with Ctrl/⌘ + Shift + Enter");
        } else {
            self.toast(format!("Checking {} views and routines for references…", deps.len()));
            self.request_sources(&r.conn_id, &schema, deps, SourcePurpose::Rename { conn_id: r.conn_id.clone(), schema: schema.clone(), target: r.target.clone(), new_name: new, script }, ctx);
        }
    }

    // ---------- UI ----------

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() || self.confirm.is_some() || self.console_delete.is_some() || self.table_editor.is_some() || self.csv.is_some() || self.rename.is_some() || self.drop.is_some() || self.restore.is_some() || self.params.is_some() || self.ask.is_some() || self.aws_add.is_some() {
            return;
        }
        if ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::O))) {
            self.open_sql_file(ctx);
            return;
        }
        // Ctrl/⌘ + Shift + T reopens the last closed console (before Ctrl/⌘ + T sees it)
        if ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND | Modifiers::SHIFT, Key::T))) {
            self.reopen_last_closed(ctx);
            return;
        }
        // Ctrl/⌘ + F: find in the editor when it has focus (again: search the
        // database); anywhere else, find in the database.
        let (find, replace) = ctx.input_mut(|i| {
            let f = i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::F));
            let r = i.consume_shortcut(&KeyboardShortcut::new(Modifiers::CTRL, Key::H)) || i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND | Modifiers::ALT, Key::F));
            (f, r)
        });
        if find || replace {
            let focused = ctx.memory(|m| m.focused());
            let in_search = focused == Some(egui::Id::new("db-search")) || self.db_search.is_some() && focused.is_none() && !find;
            match self.tabs.get_mut(self.active).filter(|t| t.tool.is_none()) {
                Some(t) if t.editor.find_focused(ctx) && find => {
                    let q = t.editor.find.query.clone();
                    self.open_db_search(Some(q).filter(|q| !q.is_empty()));
                }
                Some(t) if focused == Some(t.editor.id) || replace || (focused.is_none() && !in_search && self.db_search.is_none()) => t.editor.open_find(replace),
                _ => {
                    let sel = self.tabs.get(self.active).and_then(|t| t.editor.selected_text().map(str::to_string)).filter(|s| !s.contains('\n'));
                    self.open_db_search(sel);
                }
            }
            return;
        }
        if self.tabs.get(self.active).map(|t| t.tool.is_some()).unwrap_or(false) {
            return;
        }
        if ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::SHIFT, Key::F6))) {
            self.start_rename_from_editor();
            return;
        }
        let sc = |m: Modifiers, k: Key| KeyboardShortcut::new(m, k);
        let (run_all, run, format, new_tab, close_tab, explain, save_as, save) = ctx.input_mut(|i| {
            let run_all = i.consume_shortcut(&sc(Modifiers::COMMAND | Modifiers::SHIFT, Key::Enter));
            let run = i.consume_shortcut(&sc(Modifiers::COMMAND, Key::Enter));
            let format = i.consume_shortcut(&sc(Modifiers::CTRL | Modifiers::ALT, Key::L)) || i.consume_shortcut(&sc(Modifiers::COMMAND | Modifiers::ALT, Key::L)) || i.consume_shortcut(&sc(Modifiers::COMMAND | Modifiers::SHIFT, Key::F));
            let new_tab = i.consume_shortcut(&sc(Modifiers::COMMAND, Key::T));
            let close_tab = i.consume_shortcut(&sc(Modifiers::COMMAND, Key::W));
            let explain = i.consume_shortcut(&sc(Modifiers::COMMAND | Modifiers::SHIFT, Key::E));
            let save_as = i.consume_shortcut(&sc(Modifiers::COMMAND | Modifiers::SHIFT, Key::S));
            let save = !save_as && i.consume_shortcut(&sc(Modifiers::COMMAND, Key::S));
            (run_all, run, format, new_tab, close_tab, explain, save_as, save)
        });
        if save_as {
            self.save_active_file(true);
        } else if save {
            self.save_active_file(false);
        }
        if run_all {
            self.request_run(true, None, ctx);
        } else if run {
            self.request_run(false, None, ctx);
        }
        if explain {
            self.request_run(false, Some(false), ctx);
        }
        if format {
            self.format_active();
        }
        if new_tab {
            if let Some(id) = self.tabs.get(self.active).map(|t| t.conn_id.clone()) {
                self.open_console(&id, None, ctx);
            }
        }
        if close_tab {
            self.close_tab(self.active);
        }
    }

    fn start_rename_from_editor(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let catalog = self.catalogs.get(&tab.conn_id).map(|e| &e.catalog);
        match target_at(&tab.editor.text, tab.editor.cursor, catalog, tab.editor.dialect) {
            Some(target) => {
                let schema = catalog.map(|c| c.default_schema.clone()).unwrap_or_default();
                self.rename = Some(RenameDialog::new(tab.conn_id.clone(), schema, target, Some(tab.id)));
            }
            None => self.toast("Put the cursor on a table, column or alias to rename it"),
        }
    }

    fn format_active(&mut self) {
        if let Some(t) = self.tabs.get_mut(self.active) {
            let f = databug_sql::format_sql(&t.editor.text, t.editor.dialect);
            if !f.trim().is_empty() {
                t.editor.set_text(f);
            }
        }
    }

    fn open_sql_file(&mut self, _ctx: &egui::Context) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("SQL", &["sql"])
            .add_filter("All files", &["*"])
            .pick_file()
        else {
            return;
        };
        if let Some(i) = self.tabs.iter().position(|t| t.file_path.as_ref() == Some(&path)) {
            self.active = i;
            self.tabs[i].editor.focus();
            return;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                self.toast(format!("Couldn't open {}: {e}", path.display()));
                return;
            }
        };
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "query.sql".into());
        let conn_id = self
            .tabs
            .get(self.active)
            .map(|t| t.conn_id.clone())
            .filter(|id| !id.is_empty() && self.conn(id).is_some())
            .unwrap_or_default();
        self.open_sql_file_tab(conn_id, filename, path, text);
    }

    fn save_active_file(&mut self, save_as: bool) {
        self.save_tab_file(self.active, save_as);
    }

    fn handle_tab_file_action(&mut self, action: TabFileAction, ctx: &egui::Context) {
        match action {
            TabFileAction::Open => self.open_sql_file(ctx),
            TabFileAction::Save(i) => self.save_tab_file(i, false),
            TabFileAction::SaveAs(i) => self.save_tab_file(i, true),
        }
    }

    fn save_tab_file(&mut self, ti: usize, save_as: bool) {
        let Some(t) = self.tabs.get(ti).filter(|t| t.tool.is_none()) else {
            return;
        };
        let path = if !save_as {
            t.file_path.clone()
        } else {
            None
        };
        let path = match path {
            Some(p) => p,
            None => {
                let default_name = t
                    .file_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| {
                        let base = t.title.trim();
                        if base.ends_with(".sql") {
                            base.to_string()
                        } else if base.is_empty() {
                            "query.sql".to_string()
                        } else {
                            format!("{base}.sql")
                        }
                    });
                let mut dlg = rfd::FileDialog::new()
                    .add_filter("SQL", &["sql"])
                    .add_filter("All files", &["*"])
                    .set_file_name(&default_name);
                if let Some(dir) = t.file_path.as_ref().and_then(|p| p.parent()) {
                    dlg = dlg.set_directory(dir);
                }
                let Some(picked) = dlg.save_file() else {
                    return;
                };
                picked
            }
        };
        let contents = self.tabs[ti].editor.text.clone();
        if let Err(e) = write_file_atomic(&path, contents.as_bytes()) {
            self.toast(format!("Couldn't save {}: {e}", path.display()));
            return;
        }
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "query.sql".into());
        let t = &mut self.tabs[ti];
        t.file_path = Some(path);
        t.title = filename.clone();
        t.saved_version = Some(t.editor.version());
        t.synced = 0;
        self.toast(format!("Saved {filename}"));
    }

    /// The bar above the editor: Run, Explain, Cancel, the transaction mode
    /// (Commit and Rollback while a transaction is open) and Format.
    /// The console's databases (when the connection shows several) and
    /// schemas, for its schema picker: (databases as (conn id, name), the
    /// default schema, the console's schema, its schemas, whether it can pick).
    fn console_scope(&self, ti: usize) -> Option<ConsoleScope> {
        let t = self.tabs.get(ti)?;
        let cfg = self.conn(&t.conn_id)?;
        let entry = self.catalogs.get(&t.conn_id);
        let schemas: Vec<String> = entry.map(|e| e.catalog.schemas.iter().map(|s| s.name.clone()).collect()).unwrap_or_default();
        let default = entry.map(|e| e.catalog.default_schema.clone()).unwrap_or_default();
        let current = t.editor.schema().map(str::to_string).unwrap_or_else(|| default.clone());
        let base = ConnectionConfig::base_id(&t.conn_id).to_string();
        let base_db = self.databases.get(&base).map(|d| d.current.clone()).filter(|d| !d.is_empty()).or_else(|| self.conn(&base).map(|c| c.database.clone()).filter(|d| !d.is_empty()));
        let mut dbs: Vec<(String, String)> = Vec::new();
        if let Some(db) = base_db {
            dbs.push((base.clone(), db));
        }
        dbs.extend(self.virtuals.iter().filter(|v| ConnectionConfig::base_id(&v.id) == base).filter_map(|v| v.id.split_once('@').map(|(_, db)| (v.id.clone(), db.to_string()))));
        let db_now = dbs.iter().find(|(id, _)| *id == t.conn_id).map(|(_, d)| d.clone());
        let pickable = !matches!(cfg.kind.dialect(), Dialect::Mongo | Dialect::Redis) && (!schemas.is_empty() || dbs.len() > 1);
        Some(ConsoleScope { base, dbs, db_now, default, current, schemas, pickable })
    }

    /// What a tab's brackets say: the database (or file, or connection) and
    /// the console's schema, e.g. `store / public`.
    fn tab_scope(&self, t: &Tab) -> String {
        let Some(cfg) = self.conn(&t.conn_id) else { return String::new() };
        let db = if let Some((_, db)) = t.conn_id.split_once('@') {
            db.to_string()
        } else if cfg.kind.is_file_based() {
            std::path::Path::new(&cfg.path).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| cfg.name.clone())
        } else {
            self.databases.get(&t.conn_id).map(|d| d.current.clone()).filter(|d| !d.is_empty()).unwrap_or_else(|| {
                let d = cfg.effective_database();
                if d.is_empty() { cfg.name.clone() } else { d }
            })
        };
        if t.tool.is_some() || matches!(cfg.kind.dialect(), Dialect::Mongo | Dialect::Redis) {
            return db;
        }
        let schema = t.editor.schema().map(str::to_string).or_else(|| self.catalogs.get(&t.conn_id).map(|e| e.catalog.default_schema.clone())).unwrap_or_default();
        if schema.is_empty() || schema.eq_ignore_ascii_case(&db) {
            db
        } else {
            format!("{db} / {schema}")
        }
    }

    /// The console's toolbar, as in DataGrip: run, history, explain, stop,
    /// the transaction mode, format, and the console's schema on the right.
    fn editor_bar(&mut self, ui: &mut egui::Ui, p: &Palette, ctx: &egui::Context) {
        use crate::toolbar::{self as tb, Icon, Kind};
        let ti = self.active;
        let Some(t) = self.tabs.get(ti).filter(|t| t.tool.is_none()) else { return };
        let running = t.running.is_some();
        let (manual, in_tx) = (t.manual_tx, t.in_tx);
        let scope = self.console_scope(ti);
        let cfg = self.conn(&t.conn_id).cloned();
        let (live, connecting) = scope.as_ref().map(|s| self.liveness(&s.base)).unwrap_or((false, false));
        let mut actions: Vec<u8> = Vec::new();
        let mut pick_schema: Option<String> = None;
        let mut pick_db: Option<String> = None;
        let mut connect: Option<String> = None;
        ui.horizontal(|ui| {
            ui.set_height(tb::H);
            ui.spacing_mut().item_spacing.x = 2.0;
            let run_tip = "Run the selected code, or the whole query console when nothing is selected  (Ctrl/⌘ + Shift + Enter)\nCtrl/⌘ + Enter runs only the statement at the cursor";
            if tb::button(ui, p, Kind::Ghost, Some(Icon::Play), "", false, !running).on_hover_text(run_tip).clicked() {
                actions.push(2);
            }
            if tb::button(ui, p, Kind::Ghost, Some(Icon::Clock), "", false, true).on_hover_text("History of this query console's statements").clicked() {
                actions.push(11);
            }
            let ex = tb::button(ui, p, Kind::Ghost, Some(Icon::Plan), "", false, !running).on_hover_text("Explain plan");
            tb::dropdown(ui, &ex, 200.0, |ui| {
                if ui.button("Explain plan").on_hover_text("Ctrl/⌘ + Shift + E").clicked() {
                    actions.push(3);
                    tb::close(ui);
                }
                if ui.button("Explain analyze").on_hover_text("Runs the statement; changes are rolled back").clicked() {
                    actions.push(4);
                    tb::close(ui);
                }
            });
            if tb::button(ui, p, Kind::Ghost, Some(Icon::Stop), "", false, running).on_hover_text("Cancel on the server; press again to drop the connection").clicked() {
                actions.push(5);
            }
            tb::divider(ui, p);
            let tx = tb::button(ui, p, Kind::Ghost, None, if manual { "Tx: Manual" } else { "Tx: Auto" }, true, true).on_hover_text("When changes are committed");
            tb::dropdown(ui, &tx, 260.0, |ui| {
                if ui.selectable_label(!manual, "Auto-commit").on_hover_text("Each statement commits on its own").clicked() {
                    actions.push(6);
                    tb::close(ui);
                }
                let can_tx = cfg.as_ref().is_some_and(|c| c.kind.supports_transactions());
                let tip = if can_tx { "Changes stay in an open transaction until you commit" } else { "This database has no transactions: each statement takes effect on its own" };
                if ui.add_enabled(can_tx || manual, egui::SelectableLabel::new(manual, "Manual commit")).on_hover_text(tip).on_disabled_hover_text(tip).clicked() {
                    actions.push(7);
                    tb::close(ui);
                }
            });
            if in_tx {
                tb::badge(ui, p.warning, "Transaction open");
                if tb::button(ui, p, Kind::Ghost, Some(Icon::Check), "", false, true).on_hover_text("Commit").clicked() {
                    actions.push(8);
                }
                if tb::button(ui, p, Kind::Ghost, Some(Icon::Undo), "", false, true).on_hover_text("Roll back").clicked() {
                    actions.push(9);
                }
            }
            tb::divider(ui, p);
            if tb::button(ui, p, Kind::Ghost, Some(Icon::Format), "", false, true).on_hover_text("Reformat the query console  (Ctrl + Alt + L)").clicked() {
                actions.push(10);
            }
            let file_btn = tb::button(ui, p, Kind::Ghost, None, "File", true, true).on_hover_text("Open or save local .sql files");
            tb::dropdown(ui, &file_btn, 210.0, |ui| {
                let sc = |k: &str| if cfg!(target_os = "macos") { format!("⌘{k}") } else { format!("Ctrl+{k}") };
                if ui.add(egui::Button::new("Open .sql…").shortcut_text(sc("O"))).clicked() {
                    actions.push(12);
                    tb::close(ui);
                }
                if ui.add(egui::Button::new("Save").shortcut_text(sc("S"))).clicked() {
                    actions.push(13);
                    tb::close(ui);
                }
                if ui.add(egui::Button::new("Save As…").shortcut_text(sc("Shift+S"))).clicked() {
                    actions.push(14);
                    tb::close(ui);
                }
            });
            if cfg.is_some() && crate::ai::claude_path().is_some() && tb::button(ui, p, Kind::Ghost, None, "Ask Claude", false, true).on_hover_text("Describe a query and Claude writes it from this schema").clicked() {
                actions.push(15);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                // the console's database and schema
                if let Some(sc) = scope.as_ref().filter(|s| s.pickable || !live) {
                    let show_db = sc.dbs.len() > 1;
                    let label = match (&sc.db_now, show_db) {
                        (Some(db), true) if !sc.current.is_empty() => format!("{db} / {}", sc.current),
                        (Some(db), true) => db.clone(),
                        _ if !sc.current.is_empty() => sc.current.clone(),
                        _ => "Schema".to_string(),
                    };
                    let hover = if live { "The query console's schema: unqualified names resolve in it" } else if connecting { "Connecting…" } else { "Disconnected: click to connect" };
                    let btn = tb::button(ui, p, Kind::Ghost, Some(Icon::Schema), &label, true, !connecting).on_hover_text(hover);
                    let menu = btn.id.with("menu");
                    if !live {
                        if ui.memory(|m| m.is_popup_open(menu)) {
                            ui.memory_mut(|m| m.close_popup());
                        }
                        if btn.clicked() && !connecting {
                            connect = Some(sc.base.clone());
                        }
                    } else if self.menu_after_connect.as_deref() == Some(sc.base.as_str()) {
                        ui.memory_mut(|m| m.open_popup(menu));
                    }
                    if live {
                        tb::dropdown(ui, &btn, 300.0, |ui| {
                            let section = |ui: &mut egui::Ui, t: &str| {
                                ui.label(RichText::new(t).size(11.5).color(p.muted));
                            };
                            if show_db {
                                section(ui, "Database");
                                for (id, db) in &sc.dbs {
                                    if ui.selectable_label(*id == self.tabs[ti].conn_id, db).clicked() {
                                        pick_db = Some(id.clone());
                                        tb::close(ui);
                                    }
                                }
                                ui.separator();
                            }
                            section(ui, "Schema");
                            egui::ScrollArea::vertical().drag_to_scroll(false).id_salt("schemas").max_height(260.0).show(ui, |ui| {
                                for sname in &sc.schemas {
                                    let text = if *sname == sc.default { format!("{sname}   (default)") } else { sname.clone() };
                                    if ui.selectable_label(sname.eq_ignore_ascii_case(&sc.current), text).clicked() {
                                        pick_schema = Some(sname.clone());
                                        tb::close(ui);
                                    }
                                }
                            });
                            if sc.schemas.is_empty() {
                                ui.label(RichText::new("Loading the schema…").size(12.0).color(p.faint));
                            }
                        });
                    }
                } else if scope.is_none() && !self.connections.is_empty() {
                    let btn = tb::button(ui, p, Kind::Ghost, Some(Icon::Schema), "No connection", true, true)
                        .on_hover_text("Attach this file to a connection to run queries");
                    tb::dropdown(ui, &btn, 260.0, |ui| {
                        ui.label(RichText::new("Connection").size(11.5).color(p.muted));
                        for c in &self.connections {
                            if ui.selectable_label(false, &c.name).clicked() {
                                pick_db = Some(c.id.clone());
                                tb::close(ui);
                            }
                        }
                    });
                }
                if let Some(cfg) = &cfg {
                    if cfg.read_only {
                        tb::badge(ui, p.muted, "Read-only").on_hover_text("Statements that change data or schema are blocked");
                    }
                    if cfg.production {
                        tb::badge(ui, p.danger, "PRODUCTION").on_hover_text("Changes ask for confirmation on this connection");
                    }
                }
            });
        });
        // the pending menu opened (or sign-in failed or was cancelled): forget it
        if let Some(base) = self.menu_after_connect.clone() {
            let (live, connecting) = self.liveness(&base);
            if live || (!connecting && self.is_failed(&base)) || self.disconnected.contains(&base) {
                self.menu_after_connect = None;
            }
        }
        if let Some(id) = connect {
            self.menu_after_connect = Some(id.clone());
            self.apply(Action::Connect(id), ctx);
        }
        if let Some(id) = pick_db {
            self.set_tab_database(ti, id, ctx);
        }
        if let Some(schema) = pick_schema {
            self.set_tab_schema(ti, schema);
        }
        self.run_actions(actions, ctx);
    }

    fn run_actions(&mut self, actions: Vec<u8>, ctx: &egui::Context) {
        for a in actions {
            match a {
                2 => self.request_run(true, None, ctx),
                3 => self.request_run(false, Some(false), ctx),
                4 => self.request_run(false, Some(true), ctx),
                5 => {
                    if let Some(s) = self.tabs.get_mut(self.active).and_then(|t| t.session.as_mut()) {
                        s.cancel();
                    }
                }
                6 => {
                    if let Some(t) = self.tabs.get_mut(self.active) {
                        if t.in_tx {
                            self.toast("Commit or roll back the open transaction first");
                        } else {
                            t.manual_tx = false;
                        }
                    }
                }
                7 => {
                    if let Some(t) = self.tabs.get_mut(self.active) {
                        t.manual_tx = true;
                    }
                }
                8 => self.tx_command("COMMIT", ctx),
                9 => self.tx_command("ROLLBACK", ctx),
                10 => self.format_active(),
                11 => {
                    if let Some(t) = self.tabs.get_mut(self.active) {
                        t.bottom = if t.bottom == BottomTab::History { BottomTab::Output } else { BottomTab::History };
                    }
                }
                12 => self.open_sql_file(ctx),
                13 => self.save_active_file(false),
                14 => self.save_active_file(true),
                15 => {
                    if let Some(t) = self.tabs.get(self.active) {
                        let (tab_id, conn_id) = (t.id, t.conn_id.clone());
                        self.ensure_catalog(&conn_id, ctx);
                        self.ask = Some(crate::ai::AskDialog::new(tab_id));
                    }
                }
                _ => {}
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, p: &Palette, ctx: &egui::Context) {
        let custom_frame = custom_window_frame();
        if custom_frame || mac_title_bar() {
            // the empty parts of the toolbar act as the title bar; widgets added
            // later sit on top and get the clicks
            let bar = ui.interact(ui.max_rect().expand2(egui::vec2(12.0, 6.0)), egui::Id::new("title-bar"), Sense::click_and_drag());
            if bar.double_clicked() {
                let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
            } else if bar.drag_started_by(egui::PointerButton::Primary) {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
        }
        use crate::toolbar::{self as tb, Icon, Kind};
        // the view toggles, centered in the bar: explorer, editor, Consoles, results
        let bar = ui.max_rect();
        let toggles = egui::Rect::from_center_size(bar.center(), egui::vec2(4.0 * (tb::H + 2.0) + 3.0 * 2.0, tb::H));
        let mut views = self.settings.views;
        // a child area: placing it doesn't push the rest of the bar down a row
        {
            let ui = &mut ui.new_child(egui::UiBuilder::new().max_rect(toggles).layout(egui::Layout::left_to_right(egui::Align::Center)));
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for (icon, on, tip) in [
                    (Icon::Schema, &mut views.explorer, "Database explorer"),
                    (Icon::Terminal, &mut views.editor, "Query console editor"),
                    (Icon::List, &mut views.consoles, "Query consoles"),
                    (Icon::Page, &mut views.results, "Results and output"),
                ] {
                    let state = if *on { "shown: click to hide" } else { "hidden: click to show" };
                    if tb::toggle(ui, p, icon, *on).on_hover_text(format!("{tip} ({state})")).clicked() {
                        *on = !*on;
                    }
                }
            });
        }
        if views != self.settings.views {
            self.settings.views = views;
            self.store.save_settings(&self.settings);
        }
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            // macOS: the window's own buttons are at the left of this bar
            if mac_title_bar() {
                ui.add_space(70.0);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if custom_frame {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    window_buttons(ui, p, ctx);
                    ui.add_space(6.0);
                    ui.spacing_mut().item_spacing.x = 4.0;
                }
                let theme_btn = tb::button(ui, p, Kind::Ghost, Some(Icon::Palette), "", false, true).on_hover_text("Theme, fonts and colors");
                if self.shot_menu == Some("theme") {
                    ui.memory_mut(|m| m.open_popup(theme_btn.id.with("menu")));
                }
                tb::dropdown(ui, &theme_btn, 180.0, |ui| {
                    ui.label(RichText::new("Theme").font(bold(13.0)));
                    for k in ThemeKind::ALL {
                        if ui.selectable_label(self.settings.theme == k, k.label()).clicked() {
                            self.settings.theme = k;
                            self.store.save_settings(&self.settings);
                            tb::close(ui);
                        }
                    }
                    ui.separator();
                    // the color editor lists the editor's colors first (text,
                    // keywords, strings, …), then the interface's; a color picker
                    // can't open inside this menu, which closes when another opens
                    if ui.add(egui::Button::new("Fonts…").min_size(egui::vec2(ui.available_width(), 24.0))).on_hover_text("The interface's and the editor's fonts").clicked() {
                        self.theme_editor = true;
                        tb::close(ui);
                    }
                    if ui.add(egui::Button::new("Customize colors…").min_size(egui::vec2(ui.available_width(), 24.0))).on_hover_text("Editor text, keywords, strings, comments and the interface's colors").clicked() {
                        self.theme_editor = true;
                        tb::close(ui);
                    }
                });
                let mut check_now = false;
                let gear = tb::button(ui, p, Kind::Ghost, Some(Icon::Gear), "", false, true).on_hover_text("Settings");
                if self.shot_menu == Some("settings") {
                    ui.memory_mut(|m| m.open_popup(gear.id.with("menu")));
                }
                tb::dropdown(ui, &gear, 300.0, |ui| {
                    ui.label(RichText::new("Settings").font(bold(13.0)));
                    ui.add_space(6.0);
                    let mut changed = false;
                    // every button here is a regular button, as in the dialogs:
                    // the same height, padding and corners
                    let square = |ui: &mut egui::Ui, text: &str| ui.add(egui::Button::new(text).min_size(egui::vec2(26.0, 24.0)));
                    egui::Grid::new("settings-grid").num_columns(2).striped(false).spacing([14.0, 8.0]).show(ui, |ui| {
                        ui.label("Row limit");
                        changed |= ui.add(egui::DragValue::new(&mut self.settings.row_limit).range(100..=1_000_000).speed(100)).changed();
                        ui.end_row();

                        ui.label("Text size");
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let mut pct = (self.settings.ui_scale * 100.0).round() as i32;
                            if square(ui, "−").on_hover_text("Smaller  (Ctrl/⌘ −)").clicked() {
                                pct -= 10;
                            }
                            ui.add(egui::DragValue::new(&mut pct).range(70..=200).suffix("%").speed(1));
                            if square(ui, "+").on_hover_text("Larger  (Ctrl/⌘ +)").clicked() {
                                pct += 10;
                            }
                            ui.add_space(2.0);
                            if ui.add_enabled(pct != 100, egui::Button::new("Reset").min_size(egui::vec2(0.0, 24.0))).on_hover_text("100%  (Ctrl/⌘ 0)").clicked() {
                                pct = 100;
                            }
                            let new = (pct.clamp(70, 200) as f32) / 100.0;
                            if (new - self.settings.ui_scale).abs() > 0.001 {
                                self.settings.ui_scale = new;
                                changed = true;
                            }
                        });
                        ui.end_row();

                        ui.label("Editor font size");
                        changed |= ui.add(egui::DragValue::new(&mut self.settings.code_font_size).range(10.0..=22.0).speed(0.25)).changed();
                        ui.end_row();
                    });
                    ui.add_space(2.0);
                    ui.label(RichText::new("Text size scales the whole app.").size(11.0).color(p.faint));
                    ui.add_space(4.0);
                    changed |= crate::theme::checkbox(ui, p, &mut self.settings.auto_complete, "Show completion while typing").changed();
                    ui.add_space(4.0);
                    if crate::ai::claude_path().is_some() {
                        changed |= crate::theme::checkbox(ui, p, &mut self.settings.ai_auto_insert, "Put Claude's answers in the console").on_hover_text("Insert Claude's query (or replace the failed statement) as soon as it arrives, without clicking Insert.\nCtrl/⌘ + Z undoes it; it never runs on its own.").changed();
                        changed |= crate::theme::checkbox(ui, p, &mut self.settings.ai_on_error, "Ask Claude when a statement fails").on_hover_text("Sends a failed statement, its error and the names and types of the tables it uses (no row data) to Claude, which suggests a fix in the Output tab.\nOff: a Fix with Claude button appears instead. Sign-in and connection errors are never sent.").changed();
                    }
                    changed |= crate::theme::checkbox(ui, p, &mut self.settings.literal_quotes, "Type ' and \" directly").on_hover_text("For keyboards where those keys are dead keys, such as US-International.\nThe next key is typed plainly, so 'select' stays ASCII; use AltGr or another dead key for accents.\nIME composition is off in the editor while this is on.").changed();
                    ui.add_space(4.0);
                    ui.separator();
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("DataBug {}", crate::update::current_version())).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let label = if self.updates.checking { "Checking…" } else { "Check for updates" };
                            if ui.add_enabled(!self.updates.checking, egui::Button::new(label).min_size(egui::vec2(0.0, 24.0))).clicked() {
                                check_now = true;
                            }
                        });
                    });
                    ui.add_space(2.0);
                    changed |= crate::theme::checkbox(ui, p, &mut self.settings.check_updates, "Check for updates automatically").on_hover_text("Asks GitHub for the latest release at startup and once a day. Nothing installs without your click.").changed();
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(RichText::new("Apache-2.0 · use at your own risk, no warranty ·").size(11.0).color(p.faint));
                        if ui.add(egui::Label::new(RichText::new("License").size(11.0).color(p.accent)).sense(egui::Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            crate::update::open_page(&format!("https://github.com/{}/blob/main/LICENSE", crate::update::REPO));
                        }
                    });
                    if changed {
                        self.store.save_settings(&self.settings);
                    }
                });
                if check_now {
                    self.settings.skipped_version = None;
                    self.check_updates(true);
                }
                if self.updates.busy.is_some() {
                    // an update in progress: how far along, and a click shows the details
                    let label = match self.updates.busy_frac {
                        Some(f) => format!("Updating {:.0}%", f * 100.0),
                        None => "Updating…".to_string(),
                    };
                    if tb::button(ui, p, Kind::Ghost, None, &label, false, true).on_hover_text(self.updates.busy.clone().unwrap_or_default()).clicked() {
                        self.updates.window = true;
                    }
                    ui.add(egui::Spinner::new().size(13.0));
                } else if let Some(r) = self.updates.available.as_ref() {
                    let label = format!("Update to {}", r.version_string());
                    if tb::button(ui, p, Kind::Accent, None, &label, false, true).on_hover_text("A new version of DataBug is available").clicked() {
                        self.updates.window = true;
                    }
                }
            });
        });
    }

    fn tab_strip(&mut self, ui: &mut egui::Ui, p: &Palette) -> (Option<usize>, Vec<usize>, bool, Option<TabFileAction>) {
        let mut select = None;
        let mut close: Vec<usize> = Vec::new();
        let mut new_tab = false;
        let mut file_action: Option<TabFileAction> = None;
        let n_tabs = self.tabs.len();
        let live_tabs: HashSet<u64> = self.tabs.iter().filter(|t| self.liveness(ConnectionConfig::base_id(&t.conn_id)).0).map(|t| t.id).collect();
        // "query console 2 [store / public]": the name, then where it runs
        let scopes: Vec<String> = self.tabs.iter().map(|t| self.tab_scope(t)).collect();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            egui::ScrollArea::horizontal().drag_to_scroll(false).id_salt("tabs").max_width(ui.available_width() - 34.0).show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (i, t) in self.tabs.iter().enumerate() {
                        let active = i == self.active;
                        let color = self.conn(&t.conn_id).map(|c| connection_color(c.color)).unwrap_or(p.muted);
                        let mut job = egui::text::LayoutJob::default();
                        let name_fmt = egui::TextFormat { font_id: if active { bold(12.5) } else { FontId::proportional(12.5) }, color: if active { p.text } else { p.muted }, ..Default::default() };
                        job.append(&t.title, 0.0, name_fmt);
                        if t.is_dirty() {
                            job.append(" *", 0.0, egui::TextFormat { font_id: bold(12.5), color: p.accent, ..Default::default() });
                        }
                        if !scopes[i].is_empty() {
                            job.append(&format!("[{}]", scopes[i]), 5.0, egui::TextFormat { font_id: FontId::proportional(12.5), color: if active { p.muted } else { p.faint }, ..Default::default() });
                        }
                        let title_galley = ui.fonts(|f| f.layout_job(job));
                        let w = title_galley.size().x + 52.0;
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 30.0), Sense::click());
                        let resp = if let Some(path) = &t.file_path {
                            resp.on_hover_text(path.display().to_string())
                        } else {
                            resp
                        };
                        if active {
                            ui.painter().rect_filled(rect.shrink2(egui::vec2(0.0, 2.0)), CornerRadius::same(6), p.raised);
                            ui.painter().line_segment([egui::pos2(rect.left() + 8.0, rect.bottom() - 1.0), egui::pos2(rect.right() - 8.0, rect.bottom() - 1.0)], Stroke::new(2.0_f32, p.accent));
                        } else if resp.hovered() {
                            ui.painter().rect_filled(rect.shrink2(egui::vec2(0.0, 2.0)), CornerRadius::same(6), p.hover);
                        }
                        // filled while the connection is signed in, a ring when it isn't
                        let dot = egui::pos2(rect.left() + 12.0, rect.center().y);
                        if live_tabs.contains(&t.id) {
                            ui.painter().circle_filled(dot, 3.5, color);
                        } else {
                            ui.painter().circle_stroke(dot, 3.0, Stroke::new(1.3_f32, color));
                        }
                        ui.painter().galley(egui::pos2(rect.left() + 22.0, rect.center().y - title_galley.size().y / 2.0), title_galley, p.text);
                        if t.running.is_some() {
                            ui.painter().circle_filled(egui::pos2(rect.right() - 14.0, rect.center().y), 3.0, p.accent);
                        } else {
                            let x_rect = egui::Rect::from_center_size(egui::pos2(rect.right() - 14.0, rect.center().y), egui::vec2(16.0, 16.0));
                            let x_resp = ui.interact(x_rect, ui.id().with(("close", t.id)), Sense::click());
                            if resp.hovered() || x_resp.hovered() || active {
                                if x_resp.hovered() {
                                    ui.painter().rect_filled(x_rect, CornerRadius::same(4), p.hover);
                                }
                                ui.painter().text(x_rect.center(), egui::Align2::CENTER_CENTER, "×", FontId::proportional(14.0), p.muted);
                            }
                            if x_resp.clicked() {
                                close = vec![i];
                            }
                        }
                        if resp.clicked() {
                            select = Some(i);
                        }
                        if resp.middle_clicked() {
                            close = vec![i];
                        }
                        resp.context_menu(|ui| {
                            ui.set_min_width(190.0);
                            if t.tool.is_none() {
                                if ui.button("Open .sql file…").clicked() {
                                    file_action = Some(TabFileAction::Open);
                                    ui.close_menu();
                                }
                                if ui.button("Save").clicked() {
                                    file_action = Some(TabFileAction::Save(i));
                                    ui.close_menu();
                                }
                                if ui.button("Save As…").clicked() {
                                    file_action = Some(TabFileAction::SaveAs(i));
                                    ui.close_menu();
                                }
                                ui.separator();
                            }
                            if ui.button("Close").clicked() {
                                close = vec![i];
                                ui.close_menu();
                            }
                            if ui.add_enabled(n_tabs > 1, egui::Button::new("Close other tabs")).clicked() {
                                close = (0..n_tabs).filter(|j| *j != i).collect();
                                ui.close_menu();
                            }
                            if ui.add_enabled(i > 0, egui::Button::new("Close tabs to the left")).clicked() {
                                close = (0..i).collect();
                                ui.close_menu();
                            }
                            if ui.add_enabled(i + 1 < n_tabs, egui::Button::new("Close tabs to the right")).clicked() {
                                close = (i + 1..n_tabs).collect();
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui.button("Close all tabs").clicked() {
                                close = (0..n_tabs).collect();
                                ui.close_menu();
                            }
                        });
                    }
                });
            });
            if ui.add(egui::Button::new(RichText::new("+").size(16.0).color(p.muted)).frame(false)).on_hover_text("New query console  (Ctrl/⌘ + T)").clicked() {
                new_tab = true;
            }
        });
        (select, close, new_tab, file_action)
    }

    /// What the Consoles panel lists: per connection with an open tab or a
    /// saved console (in the explorer's order), its tabs and saved consoles.
    fn console_groups(&self, p: &Palette) -> Vec<ConsoleGroup> {
        let open_docs: HashSet<u64> = self.tabs.iter().map(|t| t.doc).collect();
        self.visible_connections()
            .into_iter()
            .filter_map(|c| {
                let mut rows = Vec::new();
                for (i, t) in self.tabs.iter().enumerate().filter(|(_, t)| ConnectionConfig::base_id(&t.conn_id) == c.id) {
                    let detail = if t.running.is_some() {
                        Some(("running…".to_string(), p.accent))
                    } else {
                        t.results.last().and_then(|r| r.elapsed).map(|d| (crate::grid::fmt_duration(d), p.faint))
                    };
                    rows.push(ConsoleRow::Open { tab: i, tool: t.tool.is_some(), active: i == self.active, title: t.title.clone(), scope: self.tab_scope(t), detail });
                }
                for e in self.consoles_for(&c.id).into_iter().filter(|e| !open_docs.contains(&e.id)) {
                    let preview = e.text.lines().map(str::trim).find(|l| !l.is_empty()).map(|l| one_line(l, 160)).unwrap_or_default();
                    rows.push(ConsoleRow::Saved { id: e.id, title: e.title.clone(), ago: ago(e.updated), preview });
                }
                (!rows.is_empty()).then(|| ConsoleGroup { live: self.liveness(&c.id).0, id: c.id, name: c.name, kind: c.kind, rows })
            })
            .collect()
    }

    fn welcome(&mut self, ui: &mut egui::Ui, p: &Palette) -> Vec<Action> {
        let mut actions = Vec::new();
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.25).max(20.0));
            ui.label(RichText::new("DataBug").font(bold(30.0)));
            ui.label(RichText::new("A fast, memory-light database client").size(14.0).color(p.muted));
            ui.add_space(22.0);
            let big = |t: &str| egui::Button::new(RichText::new(t).size(14.0)).min_size(egui::vec2(220.0, 34.0));
            if ui.add(big("New connection")).clicked() {
                actions.push(Action::NewConnection);
            }
            ui.add_space(28.0);
            let shortcuts = [("Ctrl/⌘ + Enter", "Run statement at cursor"), ("Ctrl/⌘ + Shift + Enter", "Run the selection, or everything"), ("Ctrl + Space", "Completion"), ("Ctrl/⌘ + B", "Open the definition under the cursor"), ("Ctrl + Alt + L", "Format"), ("Ctrl/⌘ + /", "Toggle comment")];
            for (k, v) in shortcuts {
                ui.horizontal(|ui| {
                    ui.add_space((ui.available_width() - 360.0).max(0.0) / 2.0);
                    ui.add_sized([170.0, 18.0], egui::Label::new(RichText::new(k).font(FontId::monospace(12.0)).color(p.muted)));
                    ui.label(RichText::new(v).color(p.faint));
                });
            }
            ui.add_space(28.0);
            ui.label(RichText::new("Free and open source under the Apache License 2.0. Use at your own risk: it's provided as is, without warranty, and the authors aren't responsible for anything that happens from using it.").size(11.0).color(p.faint));
            ui.label(RichText::new("Not affiliated with JetBrains or any database vendor; product names and logos belong to their owners.").size(11.0).color(p.faint));
        });
        actions
    }

    fn bottom_panel(&mut self, ui: &mut egui::Ui, p: &Palette, ctx: &egui::Context) {
        let mut grid_action = GridAction::None;
        let mut insert: Option<String> = None;
        let mut toast: Option<String> = None;
        let mut plan_ask: Option<crate::ai::AskDialog> = None;
        let mut fetches = Vec::new();
        let mut doc_runs: Vec<(u64, Vec<String>, String, Option<String>)> = Vec::new();
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let chip = |ui: &mut egui::Ui, selected: bool, text: String| -> bool {
                let rt = RichText::new(text).size(12.5).color(if selected { p.text } else { p.muted });
                ui.add(egui::Button::new(rt).fill(if selected { p.raised } else { Color32::TRANSPARENT }).stroke(Stroke::NONE).min_size(egui::vec2(0.0, 24.0))).clicked()
            };
            let errors = tab.output.iter().rev().take(50).any(|l| l.kind == LogKind::Error);
            let out_label = if errors && tab.bottom != BottomTab::Output { "Output •".to_string() } else { "Output".to_string() };
            if chip(ui, tab.bottom == BottomTab::Output, out_label) {
                tab.bottom = BottomTab::Output;
            }
            for i in 0..tab.results.len() {
                let label = format!("{}  {}", tab.results[i].title, group(tab.results[i].row_count()));
                if chip(ui, tab.bottom == BottomTab::Result(i), label) {
                    tab.bottom = BottomTab::Result(i);
                }
            }
            if tab.plan.is_some() && chip(ui, tab.bottom == BottomTab::Plan, "Plan".into()) {
                tab.bottom = BottomTab::Plan;
            }
            if chip(ui, tab.bottom == BottomTab::History, "History".into()) {
                tab.bottom = BottomTab::History;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if tab.bottom == BottomTab::Output && !tab.output.is_empty() {
                    if chip(ui, false, "Copy all".into()) {
                        ui.ctx().copy_text(tab.output.iter().map(log_line_text).collect::<Vec<_>>().join("\n"));
                        toast = Some("Output copied".into());
                    }
                    ui.add_space(6.0);
                }
                if let BottomTab::Result(i) = tab.bottom {
                    if let Some(d) = tab.results.get_mut(i).and_then(|r| r.docs.as_mut()) {
                        if chip(ui, !d.showing, "Table".into()) {
                            d.showing = false;
                        }
                        if chip(ui, d.showing, "Documents".into()) {
                            d.showing = true;
                        }
                        ui.add_space(10.0);
                    }
                }
                if let Some(r) = &tab.running {
                    ui.label(RichText::new(fmt_duration(r.started.elapsed())).font(FontId::monospace(12.0)).color(p.muted));
                    ui.add(egui::Spinner::new().size(13.0));
                    let label = if r.explain { "Explaining…".to_string() } else if r.stmts.len() > 1 { format!("Running {}/{}…", (r.done + 1).min(r.stmts.len()), r.stmts.len()) } else { "Running…".to_string() };
                    ui.label(RichText::new(label).color(p.accent));
                }
            });
        });
        ui.add_space(2.0);
        ui.separator();
        match tab.bottom {
            BottomTab::Result(i) if i < tab.results.len() && tab.results[i].docs.as_ref().is_some_and(|d| d.showing) => {
                let cfg = self.connections.iter().chain(self.virtuals.iter()).find(|c| c.id == tab.conn_id).cloned();
                let collection = tab.results[i].docs.as_ref().and_then(|d| d.collection.clone());
                let url_for = |doc: &str, name: &str| -> Option<String> { databug_drivers::attachment_url(cfg.as_ref()?, collection.as_deref()?, doc, name) };
                for a in crate::docview::show(ui, p, &mut tab.results[i], &url_for) {
                    match a {
                        crate::docview::DocAction::Copy(t) => {
                            ui.ctx().copy_text(t);
                            toast = Some("Copied".into());
                        }
                        crate::docview::DocAction::Fetch { doc_id, name, purpose } => fetches.push((tab.id, i, doc_id, name, purpose)),
                        crate::docview::DocAction::Run { stmts, reselect } => {
                            let source = tab.results[i].docs.as_ref().map(|d| d.source.clone()).unwrap_or_default();
                            doc_runs.push((tab.id, stmts, source, reselect));
                        }
                    }
                }
            }
            BottomTab::Result(i) if i < tab.results.len() => {
                grid_action = tab.results[i].show(ui, p);
                if let GridAction::Run(stmts) = &grid_action {
                    let r = tab.editor.cursor..tab.editor.cursor;
                    let stmts = stmts.iter().map(|s| (s.clone(), r.clone())).collect();
                    let tab_id = tab.id;
                    self.check_and_dispatch(tab_id, stmts, None, Some(i), ctx);
                    return;
                }
            }
            BottomTab::Plan if tab.plan.is_some() => {
                let pv = tab.plan.as_mut().unwrap();
                toast = pv.show(ui, p);
                if std::mem::take(&mut pv.wants_claude) {
                    plan_ask = Some(crate::ai::AskDialog::for_plan(tab.id, pv.sql.clone(), pv.plan.raw.clone()));
                }
            }
            BottomTab::History => {
                ui.horizontal(|ui| {
                    crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut self.history_filter).hint_text("Search history…"), 260.0, crate::theme::FIELD_H_COMPACT);
                    ui.label(RichText::new("Double-click to insert into the query console").size(11.5).color(p.faint));
                });
                let f = self.history_filter.to_lowercase();
                let items: Vec<&HistoryEntry> = self.history.iter().rev().filter(|h| f.is_empty() || h.sql.to_lowercase().contains(&f) || h.connection.to_lowercase().contains(&f)).collect();
                egui::ScrollArea::vertical().drag_to_scroll(false).id_salt("history").auto_shrink([false, false]).show_rows(ui, 24.0, items.len(), |ui, range| {
                    for h in &items[range] {
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 24.0), Sense::click());
                        if resp.hovered() {
                            ui.painter().rect_filled(rect, CornerRadius::same(4), p.hover);
                        }
                        ui.painter().circle_filled(egui::pos2(rect.left() + 8.0, rect.center().y), 3.0, if h.ok { p.success } else { p.danger });
                        ui.painter().text(egui::pos2(rect.left() + 20.0, rect.center().y), egui::Align2::LEFT_CENTER, ago(h.at), FontId::proportional(11.5), p.faint);
                        ui.painter().text(egui::pos2(rect.left() + 100.0, rect.center().y), egui::Align2::LEFT_CENTER, one_line(&h.connection, 18), FontId::proportional(11.5), p.muted);
                        ui.painter().text(egui::pos2(rect.left() + 240.0, rect.center().y), egui::Align2::LEFT_CENTER, one_line(&h.sql, ((rect.width() - 340.0) / 7.3).max(10.0) as usize), FontId::monospace(12.0), p.text);
                        ui.painter().text(egui::pos2(rect.right() - 8.0, rect.center().y), egui::Align2::RIGHT_CENTER, format!("{} ms", h.ms), FontId::monospace(11.5), p.faint);
                        if resp.double_clicked() {
                            insert = Some(h.sql.clone());
                        }
                        resp.on_hover_text(h.sql.chars().take(1500).collect::<String>());
                    }
                });
            }
            _ => {
                if let Some(fix) = tab.fix.as_mut() {
                    match fix_card(ui, p, fix) {
                        FixAction::None => {}
                        FixAction::Ask => fix.pending = true,
                        FixAction::Dismiss => tab.fix = None,
                        FixAction::Replace(code) => {
                            if apply_fix(&mut tab.editor, fix, &code) {
                                tab.fix = None;
                            } else {
                                toast = Some("The statement changed since it ran; copy the fix instead".into());
                            }
                        }
                        FixAction::Copy(code) => {
                            ui.ctx().copy_text(code);
                            toast = Some("Fix copied".into());
                        }
                    }
                }
                egui::ScrollArea::vertical().drag_to_scroll(false).id_salt(("output", tab.id)).stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                    if tab.output.is_empty() {
                        ui.label(RichText::new("Run a statement with Ctrl/⌘ + Enter. Messages, timings and errors show up here.").color(p.faint));
                    }
                    // messages are selectable text (drag to select, Ctrl/⌘ + C), and
                    // right-click copies a message, its SQL or the whole output
                    let line_text = log_line_text;
                    let mut copy: Option<String> = None;
                    for l in &tab.output {
                        let row = ui.horizontal_wrapped(|ui| {
                            ui.add(egui::Label::new(RichText::new(&l.at).font(FontId::monospace(11.5)).color(p.faint)).selectable(true));
                            let (icon, color) = match l.kind {
                                LogKind::Info => ("›", p.muted),
                                LogKind::Ok => ("✔", p.success),
                                LogKind::Warn => ("!", p.warning),
                                LogKind::Error => ("✖", p.danger),
                            };
                            ui.label(RichText::new(icon).color(color));
                            ui.add(egui::Label::new(RichText::new(&l.text).color(if l.kind == LogKind::Error { p.danger } else { p.text })).selectable(true));
                            if let Some(sql) = &l.sql {
                                ui.add(egui::Label::new(RichText::new(sql).font(FontId::monospace(12.0)).color(p.muted)).selectable(true));
                            }
                        });
                        let resp = ui.interact(row.response.rect, ui.id().with(("out-line", l as *const LogLine as usize)), Sense::click());
                        resp.context_menu(|ui| {
                            ui.set_min_width(180.0);
                            if ui.button("Copy message").clicked() {
                                copy = Some(l.text.clone());
                                ui.close_menu();
                            }
                            if let Some(sql) = &l.sql {
                                if ui.button("Copy SQL").clicked() {
                                    copy = Some(sql.clone());
                                    ui.close_menu();
                                }
                            }
                            if ui.button("Copy line").clicked() {
                                copy = Some(line_text(l));
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui.button("Copy all output").clicked() {
                                copy = Some(tab.output.iter().map(line_text).collect::<Vec<_>>().join("\n"));
                                ui.close_menu();
                            }
                        });
                    }
                    if let Some(t) = copy {
                        ui.ctx().copy_text(t);
                        toast = Some("Copied".into());
                    }
                });
            }
        }
        if let GridAction::Toast(t) = grid_action {
            toast = Some(t);
        }
        for (tab_id, i, doc_id, name, purpose) in fetches {
            self.fetch_attachment(tab_id, i, doc_id, name, purpose, ctx);
        }
        // a document edited or deleted in the document view: run the change,
        // then the result's query again, and select the same document
        for (tab_id, stmts, source, reselect) in doc_runs {
            let Some(t) = self.tabs.iter().find(|t| t.id == tab_id) else { continue };
            let r = t.editor.cursor..t.editor.cursor;
            let mut all: Vec<(String, Range<usize>)> = stmts.into_iter().map(|s| (s, r.clone())).collect();
            if !source.is_empty() {
                all.push((source, r.clone()));
            }
            self.doc_reselect = reselect.map(|id| (tab_id, id));
            self.check_and_dispatch(tab_id, all, None, None, ctx);
        }
        if let Some(s) = insert {
            if let Some(t) = self.tabs.get_mut(self.active) {
                let mut text = t.editor.text.trim_end().to_string();
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&s);
                t.editor.set_text(text);
                t.editor.focus();
            }
        }
        if let Some(d) = plan_ask {
            let conn = self.tabs[self.active].conn_id.clone();
            self.ensure_catalog(&conn, ctx);
            self.ask = Some(d);
        }
        if let Some(t) = toast {
            self.toast(t);
        }
    }

    /// Download an attachment through the connection's background session.
    fn fetch_attachment(&mut self, tab_id: u64, result: usize, doc_id: String, name: String, purpose: crate::docview::Purpose, ctx: &egui::Context) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else { return };
        let conn_id = tab.conn_id.clone();
        let Some(collection) = tab.results.get(result).and_then(|r| r.docs.as_ref()).and_then(|d| d.collection.clone()) else { return };
        let Some(cfg) = self.conn(&conn_id).cloned() else { return };
        if !self.meta.contains_key(&conn_id) {
            let sid = META_BIT | self.id();
            let s = self.spawn_session(sid, &cfg, ctx);
            self.meta.insert(conn_id.clone(), s);
        }
        let req = self.id();
        self.meta[&conn_id].send(Cmd::Attachment { req, collection, doc_id: doc_id.clone(), name: name.clone() });
        self.attachment_reqs.insert(req, AttachmentReq { tab_id, result, name, doc_id, purpose });
    }

    fn attachment_arrived(&mut self, req: u64, result: Result<Vec<u8>, String>) {
        use crate::docview::{Preview, Purpose};
        let Some(r) = self.attachment_reqs.remove(&req) else { return };
        let bytes = match result {
            Ok(b) => b,
            Err(e) => {
                if let Purpose::Preview(key) = &r.purpose {
                    if let Some(d) = self.tabs.iter_mut().find(|t| t.id == r.tab_id).and_then(|t| t.results.get_mut(r.result)).and_then(|v| v.docs.as_mut()) {
                        d.previews.insert(key.clone(), Preview::Failed(e.clone()));
                    }
                    return;
                }
                self.toast(format!("Couldn't download {}: {e}", r.name));
                return;
            }
        };
        match r.purpose {
            Purpose::Preview(key) => {
                if let Some(d) = self.tabs.iter_mut().find(|t| t.id == r.tab_id).and_then(|t| t.results.get_mut(r.result)).and_then(|v| v.docs.as_mut()) {
                    d.previews.insert(key, Preview::Bytes(bytes));
                }
            }
            Purpose::Open => {
                // a folder per document; names are kept (sanitized) so the
                // system picks the right app by extension
                let safe = |s: &str| s.chars().map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') { c } else { '_' }).collect::<String>();
                let dir = self.store.data_dir().join("attachments").join(safe(&r.doc_id));
                let path = dir.join(safe(&r.name).trim_start_matches('.'));
                match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, &bytes)) {
                    Ok(()) => crate::update::open_page(&path.to_string_lossy()),
                    Err(e) => self.toast(format!("Couldn't save {}: {e}", r.name)),
                }
            }
            Purpose::Save(path) => match std::fs::write(&path, &bytes) {
                Ok(()) => self.toast(format!("Saved {} ({})", r.name, crate::docview::human_size(bytes.len() as u64))),
                Err(e) => self.toast(format!("Couldn't save {}: {e}", r.name)),
            },
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            let small = |t: String, c: Color32| RichText::new(t).size(11.5).color(c);
            if let Some(t) = self.tabs.get(self.active) {
                let (txt, c) = match &t.state {
                    ConnState::Idle => ("Not connected".to_string(), p.faint),
                    ConnState::Connecting => ("Connecting…".to_string(), p.warning),
                    ConnState::Connected => ("Connected".to_string(), p.success),
                    ConnState::Failed(_) => ("Connection failed".to_string(), p.danger),
                };
                ui.label(small(format!("● {txt}"), c));
                if let Some(e) = self.catalogs.get(&t.conn_id) {
                    if e.loading {
                        ui.label(small("Introspecting…".into(), p.muted));
                    } else if e.catalog.introspected_at > 0 {
                        ui.label(small(format!("Schema: {} objects, {}", e.catalog.table_count(), ago(e.catalog.introspected_at)), p.muted));
                    }
                }
                let diags = t.editor.diagnostics();
                let errs = diags.iter().filter(|d| d.severity == databug_sql::Severity::Error).count();
                let warns = diags.len() - errs;
                if errs > 0 {
                    ui.label(small(format!("{errs} problem{}", if errs == 1 { "" } else { "s" }), p.danger));
                }
                if warns > 0 {
                    ui.label(small(format!("{warns} warning{}", if warns == 1 { "" } else { "s" }), p.warning));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.mem.0.elapsed() > Duration::from_secs(1) {
                    self.mem = (Instant::now(), rss_bytes());
                }
                if let Some(b) = self.mem.1 {
                    ui.label(small(format!("{} MB", b / (1024 * 1024)), p.faint)).on_hover_text("Resident memory of this process");
                }
                if let Some(t) = self.tabs.get(self.active) {
                    let bytes: usize = t.results.iter().map(|r| r.heap_bytes()).sum();
                    if bytes > 0 {
                        ui.label(small(format!("results {}", human_bytes(bytes)), p.faint));
                    }
                    let (l, c) = t.editor.line_col();
                    ui.label(small(format!("Ln {l}, Col {c}"), p.muted));
                    ui.label(small(match t.editor.dialect {
                        Dialect::ClickHouse => "ClickHouse SQL",
                        Dialect::Postgres => "PostgreSQL",
                        Dialect::MySql => "MySQL",
                        Dialect::MsSql => "T-SQL",
                        Dialect::Sqlite => "SQLite",
                        Dialect::Mongo => "Mongo shell",
                        Dialect::Redis => "Redis",
                        Dialect::PartiQl => "PartiQL",
                        Dialect::Athena => "Athena SQL",
                    }.into(), p.muted));
                }
            });
        });
    }

    fn confirm_window(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(c) = &self.confirm else { return };
        let mut decision: Option<bool> = None;
        egui::Window::new(RichText::new(&c.title).font(bold(15.0)))
            .id(egui::Id::new("confirm"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, -40.0])
            .fixed_size([520.0, 0.0])
            .show(ctx, |ui| {
                for r in &c.reasons {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("⚠").color(p.warning));
                        ui.label(r);
                    });
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(egui::Button::new(RichText::new("Run anyway").color(Color32::WHITE)).fill(p.danger)).clicked() {
                            decision = Some(true);
                        }
                        if ui.button("Cancel").clicked() {
                            decision = Some(false);
                        }
                    });
                });
                if ui.input(|i| i.key_pressed(Key::Escape)) {
                    decision = Some(false);
                }
            });
        if let Some(go) = decision {
            let c = self.confirm.take().unwrap();
            if go {
                if let Some(ti) = self.tabs.iter().position(|t| t.id == c.tab_id) {
                    self.dispatch(ti, c.stmts, c.explain, c.edit_refresh, ctx);
                }
            }
        }
    }

    /// Delete all query consoles…: says how many, then closes the
    /// connection's tabs and deletes its consoles, open and closed.
    fn console_delete_window(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(base) = self.console_delete.clone() else { return };
        let Some(name) = self.conn(&base).map(|c| c.name.clone()) else {
            self.console_delete = None;
            return;
        };
        let tabs: Vec<usize> = self.tabs.iter().enumerate().filter(|(_, t)| ConnectionConfig::base_id(&t.conn_id) == base).map(|(i, _)| i).collect();
        let mut docs: Vec<u64> = self.consoles_for(&base).iter().map(|e| e.id).collect();
        docs.extend(tabs.iter().filter(|&&i| self.tabs[i].tool.is_none()).map(|&i| self.tabs[i].doc));
        docs.sort_unstable();
        docs.dedup();
        let mut decision: Option<bool> = None;
        egui::Window::new(RichText::new(format!("Delete {name}'s query consoles?")).font(bold(15.0)))
            .id(egui::Id::new("console-delete"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, -40.0])
            .fixed_size([440.0, 0.0])
            .show(ctx, |ui| {
                let n = docs.len();
                let what = if n == 1 { "1 query console".to_string() } else { format!("{n} query consoles") };
                ui.label(format!("This closes {name}'s open tabs and deletes {what}, with the SQL in them. It can't be undone."));
                ui.add_space(10.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new(RichText::new("Delete").color(Color32::WHITE)).fill(p.danger)).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
                if ui.input(|i| i.key_pressed(Key::Escape)) {
                    decision = Some(false);
                }
            });
        if let Some(go) = decision {
            self.console_delete = None;
            if go {
                self.close_tabs(tabs);
                for d in docs {
                    self.delete_saved_editor(d);
                }
            }
        }
    }

    fn dialog_window(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(d) = self.dialog.as_mut() else { return };
        match d.show(ctx, p, self.rt.handle(), &self.logos) {
            DialogOutcome::Open => {}
            DialogOutcome::Cancel => {
                self.dialog = None;
                self.editing_conn = None;
            }
            DialogOutcome::Save => {
                let d = self.dialog.take().unwrap();
                let cfg = d.cfg.clone();
                if !d.password.is_empty() {
                    let ok = self.store.set_password(&cfg.id, &d.password, true);
                    if !ok {
                        self.toast("The system keychain isn't available, so the password is kept for this session only");
                    }
                } else if !d.is_new {
                    self.store.forget_password(&cfg.id);
                }
                // the SSH password or key passphrase: its own keychain entry
                let ssh_id = databug_core::SshTunnel::secret_id(&cfg.id);
                let old_ssh = self.store.password(&ssh_id).unwrap_or_default();
                if cfg.ssh.is_some() && !d.ssh_secret.is_empty() {
                    if !self.store.set_password(&ssh_id, &d.ssh_secret, true) {
                        self.toast("The system keychain isn't available, so the SSH secret is kept for this session only");
                    }
                } else if !old_ssh.is_empty() {
                    self.store.forget_password(&ssh_id);
                }
                let ssh_unchanged = (if cfg.ssh.is_some() { d.ssh_secret.as_str() } else { "" }) == old_ssh;
                let only_view = self.conn(&cfg.id).map(|old| {
                    let mut a = serde_json::to_value(old).ok();
                    let mut b = serde_json::to_value(&cfg).ok();
                    for v in [&mut a, &mut b].into_iter().flatten() {
                        if let Some(o) = v.as_object_mut() {
                            o.remove("visible_schemas");
                            o.remove("visible_databases");
                            o.remove("database_schemas");
                            o.remove("name");
                            o.remove("color");
                        }
                    }
                    a == b
                }).unwrap_or(false) && d.password == self.store.password(&cfg.id).unwrap_or_default() && ssh_unchanged;
                match self.connections.iter_mut().find(|c| c.id == cfg.id) {
                    Some(existing) => *existing = cfg.clone(),
                    None => {
                        self.connections.push(cfg.clone());
                        // new connections join the project you're in
                        if let Some(pid) = self.settings.current_project.clone() {
                            if let Some(pr) = self.projects.iter_mut().find(|p| p.id == pid) {
                                pr.connections.push(cfg.id.clone());
                                self.store.save_projects(&self.projects);
                            }
                        }
                    }
                }
                self.store.save_connections(&self.connections);
                self.rebuild_virtuals();
                if only_view {
                    self.editing_conn = None;
                    return;
                }
                // settings changed: drop open sessions so they reconnect with the new values
                for t in self.tabs.iter_mut().filter(|t| ConnectionConfig::base_id(&t.conn_id) == cfg.id && t.running.is_none()) {
                    t.session = None;
                    t.state = ConnState::Idle;
                    t.in_tx = false;
                    t.editor.dialect = cfg.kind.dialect();
                }
                self.meta.retain(|k, _| ConnectionConfig::base_id(k) != cfg.id);
                self.meta_state.retain(|k, _| ConnectionConfig::base_id(k) != cfg.id);
                self.refreshed.retain(|k| ConnectionConfig::base_id(k) != cfg.id);
                self.databases.remove(&cfg.id);
                self.failed.remove(&cfg.id);
                if d.is_new {
                    self.open_console(&cfg.id, None, ctx);
                } else {
                    self.refresh_catalog(&cfg.id, ctx);
                }
                self.editing_conn = None;
            }
        }
    }


    fn tool_ui(&mut self, ui: &mut egui::Ui, p: &Palette, ctx: &egui::Context) {
        let ti = self.active;
        let conns = self.connections.clone();
        let catalogs = &self.catalogs;
        let lookup = |id: &str| catalogs.get(id).map(|e| e.catalog.clone());
        let mut er_action = ErAction::None;
        let mut cmp_action = CompareAction::None;
        let mut roles_action = crate::roles_view::RolesAction::None;
        match self.tabs[ti].tool.as_mut() {
            Some(Tool::Er(v)) => er_action = v.show(ui, p),
            Some(Tool::Compare(v)) => cmp_action = v.show(ui, p, &conns, &lookup),
            Some(Tool::Roles(v)) => roles_action = v.show(ui, p),
            None => {}
        }
        if let crate::roles_view::RolesAction::Script(title, script) = roles_action {
            if let Some(Tool::Roles(v)) = &self.tabs[ti].tool {
                let id = v.conn_id.clone();
                self.open_script(&id, &title, script, ctx);
            }
        }
        let tab_id = self.tabs[ti].id;
        match er_action {
            ErAction::EditTable(t) => {
                if let Some(Tool::Er(v)) = &self.tabs[ti].tool {
                    let (c, s) = (v.conn_id.clone(), v.schema.clone());
                    self.apply(Action::EditTable(c, s, t), ctx);
                }
            }
            ErAction::Copy(text, msg) => {
                ctx.copy_text(text);
                self.toast(msg);
            }
            ErAction::Refresh => {
                let (c, s) = match &self.tabs[ti].tool {
                    Some(Tool::Er(v)) => (v.conn_id.clone(), v.schema.clone()),
                    _ => return,
                };
                if let Some(schema) = self.catalog(&c).and_then(|cat| cat.schema(&s)).cloned() {
                    if let Some(Tool::Er(v)) = self.tabs[ti].tool.as_mut() {
                        v.load(&schema);
                    }
                }
            }
            ErAction::None => {}
        }
        match cmp_action {
            CompareAction::Start => self.start_compare(tab_id, ctx),
            CompareAction::OpenScript(script) => {
                if let Some(Tool::Compare(v)) = &self.tabs[ti].tool {
                    let target = v.right.0.clone();
                    self.open_script(&target, "Migration", script, ctx);
                }
            }
            CompareAction::RunScript(script) => {
                if let Some(Tool::Compare(v)) = &self.tabs[ti].tool {
                    let target = v.right.0.clone();
                    self.run_in_console(&target, script, true, Some("Migration applied; compare again to confirm".into()), ctx);
                }
            }
            CompareAction::None => {}
        }
    }

    fn modal_windows(&mut self, ctx: &egui::Context, p: &Palette) {
        if let Some(d) = self.aws_add.as_mut() {
            use crate::aws_discovery::DiscoveryOutcome;
            match d.show(ctx, p, self.rt.handle(), &self.connections) {
                DiscoveryOutcome::Open => {}
                DiscoveryOutcome::Close => self.aws_add = None,
                DiscoveryOutcome::Add(cfgs) => {
                    self.aws_add = None;
                    let n = cfgs.len();
                    let project = self.settings.current_project.clone();
                    for cfg in cfgs {
                        if let Some(pr) = project.as_ref().and_then(|pid| self.projects.iter_mut().find(|p| &p.id == pid)) {
                            pr.connections.push(cfg.id.clone());
                        }
                        self.connections.push(cfg);
                    }
                    if project.is_some() {
                        self.store.save_projects(&self.projects);
                    }
                    self.store.save_connections(&self.connections);
                    self.rebuild_virtuals();
                    self.toast(format!("Added {n} connection{} from AWS", if n == 1 { "" } else { "s" }));
                }
            }
        }
        if let Some(ed) = self.table_editor.as_mut() {
            match ed.show(ctx, p) {
                EditorOutcome::Open => {}
                EditorOutcome::Cancel => self.table_editor = None,
                EditorOutcome::Execute(script) => {
                    let ed = self.table_editor.take().unwrap();
                    self.run_in_console(&ed.conn_id, script, true, Some("Table updated".into()), ctx);
                }
                EditorOutcome::OpenInConsole(script) => {
                    let ed = self.table_editor.take().unwrap();
                    self.open_script(&ed.conn_id, "Table DDL", script, ctx);
                }
            }
        }
        if let Some(imp) = self.csv.as_mut() {
            match imp.show(ctx, p) {
                ImportOutcome::Open => {}
                ImportOutcome::Cancel => self.csv = None,
                ImportOutcome::Run { stmts, summary } => {
                    let imp = self.csv.take().unwrap();
                    self.run_import(&imp.conn_id, stmts, summary, ctx);
                }
            }
        }
        if let Some(r) = self.rename.as_mut() {
            match r.show(ctx, p) {
                RenameOutcome::Open => {}
                RenameOutcome::Cancel => self.rename = None,
                RenameOutcome::Apply => self.apply_rename(ctx),
            }
        }
        if let Some(ad) = self.assembly.as_mut() {
            match ad.show(ctx, p) {
                AssemblyOutcome::Open => {}
                AssemblyOutcome::Cancel => self.assembly = None,
                AssemblyOutcome::Script => {
                    let ad = self.assembly.take().unwrap();
                    let text = format!("-- Review before running\n{}", ad.script());
                    self.open_script(&ad.conn_id, &ad.title(), text, ctx);
                }
                AssemblyOutcome::Apply => {
                    let ad = self.assembly.take().unwrap();
                    self.run_assembly(ad, ctx);
                }
            }
        }
        if let Some(dd) = self.drop.as_mut() {
            match dd.show(ctx, p) {
                DropOutcome::Open => {}
                DropOutcome::Cancel => self.drop = None,
                DropOutcome::Script => {
                    let dd = self.drop.take().unwrap();
                    let text = format!("-- Review before running: this permanently {}s {}\n{}", dd.verb().to_lowercase(), dd.what(), dd.script());
                    self.open_script(&dd.conn_id, &format!("{} {}", dd.verb(), dd.what()), text, ctx);
                }
                DropOutcome::Drop => {
                    let dd = self.drop.take().unwrap();
                    self.run_drop(dd, ctx);
                }
            }
        }
        let restore_out = self.restore.as_mut().map(|rd| (rd.show(ctx, p), rd.conn_id.clone()));
        match restore_out {
            Some((RestoreOutcome::Close, _)) => self.restore = None,
            Some((RestoreOutcome::Restored, id)) => self.refresh_catalog(&id, ctx),
            Some((RestoreOutcome::Start, id)) => {
                if let (Some(cfg), Some(exe)) = (self.conn(&id).cloned(), crate::restore::pg_restore_path()) {
                    let pw = self.store.password(ConnectionConfig::base_id(&cfg.id));
                    let ssh = cfg.ssh.as_ref().and_then(|_| self.store.password(&databug_core::SshTunnel::secret_id(&cfg.id)));
                    if let Some(rd) = self.restore.as_mut() {
                        let (rx, child) = crate::restore::start(exe, cfg, pw, ssh, rd.options(), rd.path().to_path_buf(), self.rt.handle().clone(), ctx.clone());
                        rd.phase = crate::restore::Phase::Running { rx, child };
                    }
                }
            }
            _ => {}
        }
        if let Some(pd) = self.params.as_mut() {
            match pd.show(ctx, p) {
                ParamsOutcome::Open => {}
                ParamsOutcome::Cancel => self.params = None,
                ParamsOutcome::Run => {
                    let pd = self.params.take().unwrap();
                    let values = pd.values_map();
                    if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == pd.tab_id) {
                        for (k, v) in &values {
                            tab.param_values.insert(k.clone(), v.clone());
                        }
                        let dialect = tab.editor.dialect;
                        let substituted: Vec<(String, Range<usize>)> = pd
                            .stmts
                            .into_iter()
                            .map(|(sql, range)| (databug_sql::params::substitute_params(&sql, dialect, &values), range))
                            .collect();
                        self.check_and_dispatch(pd.tab_id, substituted, pd.explain, pd.edit_refresh, ctx);
                    }
                }
                ParamsOutcome::RunAsIs => {
                    let pd = self.params.take().unwrap();
                    self.check_and_dispatch(pd.tab_id, pd.stmts, pd.explain, pd.edit_refresh, ctx);
                }
            }
        }
        self.ask_window(ctx, p);
    }

    fn ask_window(&mut self, ctx: &egui::Context, p: &Palette) {
        use crate::ai::{self, AskOutcome};
        let Some(tab_id) = self.ask.as_ref().map(|d| d.tab_id) else { return };
        let Some(ti) = self.tabs.iter().position(|t| t.id == tab_id) else {
            self.ask = None;
            return;
        };
        let conn_id = self.tabs[ti].conn_id.clone();
        let loading = self.catalogs.get(&conn_id).is_none_or(|e| e.loading);
        let auto = self.settings.ai_auto_insert;
        match self.ask.as_mut().unwrap().show(ctx, p, loading, auto) {
            AskOutcome::Open => {}
            AskOutcome::Cancel => self.ask = None,
            AskOutcome::Ask => {
                let Some(kind) = self.conn(&conn_id).map(|c| c.kind) else { return };
                let ed = &self.tabs[ti].editor;
                let plan = self.ask.as_ref().and_then(|d| d.plan.clone());
                let schema_ctx = self
                    .catalog(&conn_id)
                    .map(|c| match &plan {
                        // only the tables the query and its plan touch
                        Some((sql, raw)) => ai::schema_context(&ai::tables_in(c, &[sql, raw]), ed.schema().unwrap_or(&c.default_schema), kind),
                        None => ai::schema_context(c, ed.schema().unwrap_or(&c.default_schema), kind),
                    })
                    .unwrap_or_default();
                let dlg = self.ask.as_mut().unwrap();
                let prompt = match &plan {
                    Some((sql, raw)) => ai::build_plan_prompt(dlg.request(), kind, &schema_ctx, sql, raw),
                    None => ai::build_prompt(dlg.request(), kind, &schema_ctx, ed.selected_text().unwrap_or(&ed.text)),
                };
                dlg.begin(ai::start(prompt, ctx.clone()));
            }
            AskOutcome::Insert(code) => {
                self.tabs[ti].editor.insert(&code);
                self.tabs[ti].editor.focus();
                self.ask = None;
            }
            AskOutcome::AutoInsert(code, notes) => {
                self.tabs[ti].editor.insert(&code);
                self.tabs[ti].editor.focus();
                self.ask = None;
                self.toast(auto_insert_toast("Claude's query is in the console", &notes));
            }
        }
    }

    /// CSV imports can be thousands of statements: run them as one job in a
    /// dedicated console without pasting them into the editor.
    fn run_import(&mut self, conn_id: &str, stmts: Vec<String>, summary: String, ctx: &egui::Context) {
        let ti = self.open_console(conn_id, Some(format!("-- {summary}\n-- ({} statements)\n", stmts.len())), ctx);
        self.tabs[ti].title = "Import".into();
        self.tabs[ti].after_job = Some((true, Some(summary)));
        let stmts = stmts.into_iter().map(|s| (s, 0..0)).collect();
        let tab_id = self.tabs[ti].id;
        self.check_and_dispatch(tab_id, stmts, None, None, ctx);
    }

    fn toasts(&mut self, ctx: &egui::Context, p: &Palette) {
        let now = Instant::now();
        self.toasts.retain(|t| t.until > now);
        if self.toasts.is_empty() {
            return;
        }
        let next = self.toasts.iter().map(|t| t.until).min().unwrap();
        ctx.request_repaint_after(next - now);
        egui::Area::new(egui::Id::new("toasts")).anchor(egui::Align2::RIGHT_BOTTOM, [-16.0, -40.0]).order(egui::Order::Foreground).show(ctx, |ui| {
            for t in &self.toasts {
                egui::Frame::popup(ui.style()).fill(p.raised).corner_radius(CornerRadius::same(8)).inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| {
                    ui.set_max_width(420.0);
                    ui.label(&t.text);
                });
                ui.add_space(6.0);
            }
        });
    }

    fn drive_screenshot(&mut self, ctx: &egui::Context) {
        let compare_done = self.tabs.last().map(|t| matches!(&t.tool, Some(Tool::Compare(c)) if c.phase == Phase::Done)).unwrap_or(false);
        // servers queued to sign in (DATABUG_SHOT_PASSWORDS)
        for id in ctx.data_mut(|d| d.remove_temp::<Vec<String>>(egui::Id::new("shot-connect"))).unwrap_or_default() {
            self.refresh_catalog(&id, ctx);
        }
        let Some(plan) = self.screenshot.as_mut() else { return };
        ctx.request_repaint();
        plan.wait_frames += 1;
        if plan.scene == "update" && plan.step == 0 {
            plan.step = 99;
            // test harness: check for an update, optionally install it, and quit
            match crate::update::check() {
                Ok(Some(r)) => {
                    eprintln!("update: {} available ({} assets)", r.version_string(), r.assets.len());
                    if std::env::var_os("DATABUG_UPDATE_INSTALL").is_some() {
                        let res = crate::update::install(&r, &|s, _| eprintln!("update: {s}"));
                        eprintln!("update: install {}", match res { Ok(_) => "ok".to_string(), Err(e) => format!("failed: {e}") });
                    }
                }
                Ok(None) => eprintln!("update: up to date ({})", crate::update::current_version()),
                Err(e) => eprintln!("update: check failed: {e}"),
            }
            eprintln!("update: install kind {:?}", crate::update::install_kind());
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        match plan.step {
            0 if plan.wait_frames > 3 => {
                if plan.scene == "light" {
                    self.settings.theme = ThemeKind::Light;
                }
                // any scene in another theme, by its menu name: DATABUG_SHOT_THEME=Purple
                if let Some(k) = std::env::var("DATABUG_SHOT_THEME").ok().and_then(|t| ThemeKind::ALL.into_iter().find(|k| k.label().eq_ignore_ascii_case(&t))) {
                    self.settings.theme = k;
                }
                // scenes against a live server: its password, kept in memory only
                if let (Ok(pw), Some(c)) = (std::env::var("DATABUG_SHOT_PASSWORD"), self.connections.first()) {
                    let id = c.id.clone();
                    self.store.set_password(&id, &pw, false);
                }
                // more servers, by connection name: `Name=password;Other=…`; they
                // sign in so the explorer shows them connected
                for pair in std::env::var("DATABUG_SHOT_PASSWORDS").unwrap_or_default().split(';') {
                    if let Some((name, pw)) = pair.split_once('=') {
                        if let Some(id) = self.connections.iter().find(|c| c.name == name).map(|c| c.id.clone()) {
                            self.store.set_password(&id, pw, false);
                            ctx.data_mut(|d| d.get_temp_mut_or_default::<Vec<String>>(egui::Id::new("shot-connect")).push(id));
                        }
                    }
                }
                plan.step = 1;
                plan.wait_frames = 0;
                // `couch…` scenes: the first connection is a CouchDB server with a
                // `store` database (see the scene list in docs/development.md)
                // `clickhouse`: the first connection is a ClickHouse server with a `store` database
                let couch = plan.scene.starts_with("couch") || plan.scene.starts_with("redis") || plan.scene == "clickhouse";
                let couch_sql = if plan.scene.starts_with("redis") {
                    "# the top players, a user and the newest orders\nZREVRANGE leaderboard 0 4 WITHSCORES"
                } else if plan.scene == "clickhouse" {
                    "-- revenue by day and status\nSELECT toDate(created) AS day, status, count() AS orders, sum(total) AS revenue\nFROM store.orders\nGROUP BY day, status\nORDER BY day DESC, revenue DESC\nLIMIT 100;"
                } else {
                    "// photos and products\ndb.store.find({type: {$in: [\"photo\", \"product\"]}})"
                };
                if plan.scene.starts_with("pg") {
                    let id = self.connections.first().map(|c| c.id.clone()).unwrap_or_default();
                    self.open_console(&id, Some(DEMO_SQL.into()), ctx);
                } else if couch {
                    let id = self.connections.first().map(|c| c.id.clone()).unwrap_or_default();
                    self.open_console(&id, Some(couch_sql.into()), ctx);
                } else {
                    self.open_sample(ctx);
                }
                if let Some(t) = self.tabs.get_mut(self.active) {
                    t.editor.cursor = if couch { couch_sql.len() } else { DEMO_SQL.len() - 2 };
                    t.editor.selection = None;
                }
                self.request_run(false, None, ctx);
            }
            1 => {
                if plan.wait_frames > 600 {
                    eprintln!("screenshot: timed out waiting for the sample query");
                    eprintln!("connections: {}", self.connections.len());
                    if let Some(t) = self.tabs.get(self.active) {
                        for l in &t.output {
                            eprintln!("  output: {}", l.text);
                        }
                        if let Some(e) = self.catalogs.get(&t.conn_id) {
                            eprintln!("  catalog: loading={} tables={} error={:?}", e.loading, e.catalog.table_count(), e.error);
                        }
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                let ready = self.tabs.get(self.active).map(|t| t.running.is_none() && !t.results.is_empty()).unwrap_or(false);
                let cat_ready = self.tabs.get(self.active).and_then(|t| self.catalogs.get(&t.conn_id)).map(|e| !e.loading && e.catalog.table_count() > 0).unwrap_or(false);
                if ready && cat_ready && plan.wait_frames > 5 {
                    plan.step = 2;
                    plan.wait_frames = 0;
                    let scene = plan.scene.clone();
                    match scene.as_str() {
                        "pg-explorer" => {
                            let id = self.connections.first().map(|c| c.id.clone()).unwrap_or_default();
                            self.explorer.open_key(format!("s:{id}:public"));
                            for k in ["Table", "MaterializedView", "Procedure", "Function", "TableFunction", "Trigger", "Sequence"] {
                                self.explorer.open_key(format!("g:{id}:public:{k}"));
                            }
                            self.explorer.open_key(format!("t:{id}:public:orders"));
                            self.explorer.selected = Some(format!("t:{id}:public:orders"));
                        }
                        "compare" => {
                            // a second SQLite database with a slightly different schema
                            let src = self.tabs[self.active].conn_id.clone();
                            let path = std::env::temp_dir().join(format!("databug-staging-{}.db", std::process::id()));
                            let _ = std::fs::remove_file(&path);
                            let mut cfg = ConnectionConfig::new(DbKind::Sqlite);
                            cfg.name = "Store staging".into();
                            cfg.path = path.display().to_string();
                            cfg.color = [224, 176, 74];
                            let ddl = "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT, city TEXT);\n\
                                CREATE TABLE products (id INTEGER PRIMARY KEY, sku TEXT NOT NULL, name TEXT NOT NULL, price NUMERIC(10,2) NOT NULL);\n\
                                CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL REFERENCES customers(id), status TEXT NOT NULL, total NUMERIC(12,2));\n\
                                CREATE TABLE coupons (code TEXT PRIMARY KEY, percent INTEGER NOT NULL);";
                            let c2 = cfg.clone();
                            let _ = self.rt.block_on(async move {
                                let mut c = databug_drivers::connect(&c2, None).await?;
                                let sink: databug_drivers::Sink = std::sync::Arc::new(|_| {});
                                for r in split_statements(ddl, Dialect::Sqlite) {
                                    c.execute(&ddl[r], &ExecOptions::default(), &sink).await?;
                                }
                                anyhow::Ok(())
                            });
                            let dst = cfg.id.clone();
                            self.connections.push(cfg);
                            self.apply(Action::Compare(src.clone(), "main".into()), ctx);
                            if let Some(Tool::Compare(cv)) = self.tabs.last_mut().and_then(|t| t.tool.as_mut()) {
                                cv.right = (dst, "main".into());
                            }
                            let tid = self.tabs.last().map(|t| t.id).unwrap_or(0);
                            self.start_compare(tid, ctx);
                        }
                        "pg-compare" => {
                            let id = self.connections.first().map(|c| c.id.clone()).unwrap_or_default();
                            self.apply(Action::Compare(id.clone(), "public".into()), ctx);
                            if let Some(Tool::Compare(cv)) = self.tabs.last_mut().and_then(|t| t.tool.as_mut()) {
                                cv.right = (id, "staging".into());
                            }
                            let tid = self.tabs.last().map(|t| t.id).unwrap_or(0);
                            self.start_compare(tid, ctx);
                        }
                        "table" => {
                            let id = self.tabs[self.active].conn_id.clone();
                            self.apply(Action::EditTable(id, "main".into(), "orders".into()), ctx);
                            if let Some(ed) = self.table_editor.as_mut() {
                                ed.add_column("shipped_at", "TEXT");
                            }
                        }
                        "er" => {
                            let id = self.tabs[self.active].conn_id.clone();
                            self.apply(Action::ErDiagram(id, "main".into()), ctx);
                        }
                        "csv" => {
                            let id = self.tabs[self.active].conn_id.clone();
                            let path = std::env::temp_dir().join("suppliers.csv");
                            let _ = std::fs::write(&path, "Supplier ID,Name,Country,Rating,On time %\n1,Acme Wire,US,4.6,97.5\n2,Delta Fab,MX,4.1,91\n3,Northern Copper,CA,4.8,99.1\n4,Gulf Cable,US,,88\n");
                            let tables = self.catalog(&id).and_then(|c| c.schema("main")).map(|s| s.tables.clone()).unwrap_or_default();
                            self.csv = Some(CsvImport::new(id, "main".into(), DbKind::Sqlite, path, tables, None));
                        }
                        "csv-run" => {
                            let id = self.tabs[self.active].conn_id.clone();
                            let path = std::env::temp_dir().join("suppliers.csv");
                            let _ = std::fs::write(&path, "Supplier ID,Name,Country,Rating\n1,Acme Wire,US,4.6\n2,Delta Fab,MX,4.1\n3,Northern Copper,CA,4.8\n4,Gulf Cable,US,\n");
                            let imp = CsvImport::new(id.clone(), "main".into(), DbKind::Sqlite, path, vec![], None);
                            if let Ok((stmts, summary)) = imp.statements() {
                                self.run_import(&id, stmts, summary, ctx);
                            }
                        }
                        "table-exec" => {
                            let id = self.tabs[self.active].conn_id.clone();
                            self.apply(Action::EditTable(id.clone(), "main".into(), "orders".into()), ctx);
                            if let Some(mut ed) = self.table_editor.take() {
                                ed.add_column("shipped_at", "TEXT");
                                let script = ed.script();
                                self.run_in_console(&id, script, true, Some("Table updated".into()), ctx);
                            }
                        }
                        "edit-object" => {
                            let id = self.tabs[self.active].conn_id.clone();
                            self.apply(Action::EditObject(id, "main".into(), SourceRef::relation("customer_totals", ObjectKind::View)), ctx);
                        }
                        "rename-apply" | "rename" => {
                            if let Some(t) = self.tabs.get_mut(self.active) {
                                let text = "SELECT o.id, o.total, c.name\nFROM orders o\nJOIN customers c ON c.id = o.customer_id\nWHERE o.total > 500;\n".to_string();
                                let cursor = text.find("o.total").unwrap() + 4;
                                t.editor.set_text(text);
                                t.editor.select(cursor..cursor);
                            }
                        }
                        "pg" => {
                            if let Some(t) = self.tabs.get_mut(self.active) {
                                t.editor.cursor = 40;
                            }
                            self.request_run(false, Some(true), ctx);
                        }
                        "clickhouse" => {
                            let id = self.tabs[self.active].conn_id.clone();
                            self.explorer.open_key(format!("c:{id}"));
                            self.explorer.open_key(format!("s:{id}:store"));
                            self.explorer.open_key(format!("g:{id}:store:Table"));
                            self.explorer.open_key(format!("g:{id}:store:View"));
                            self.explorer.open_key(format!("t:{id}:store:orders"));
                        }
                        "redis" => {
                            // keep the console's Redis commands (step 2 adds a line and completes it)
                            let id = self.tabs[self.active].conn_id.clone();
                            self.explorer.open_key(format!("c:{id}"));
                            self.explorer.open_key(format!("g:{id}:db0:Key"));
                        }
                        "couch-docs" | "couch-fields" | "couch-edit" => {
                            let id = if scene == "couch-fields" { "product:001" } else { "photo:0001" };
                            if let Some(d) = self.tabs.get_mut(self.active).and_then(|t| t.results.first_mut()).and_then(|r| r.docs.as_mut()) {
                                d.select_id(id);
                            }
                        }
                        "plan" => {
                            if let Some(t) = self.tabs.get_mut(self.active) {
                                t.editor.cursor = 40;
                            }
                            self.request_run(false, Some(false), ctx);
                        }
                        "reconnect" => {
                            let id = self.tabs[self.active].conn_id.clone();
                            self.apply(Action::Disconnect(id.clone()), ctx);
                            self.apply(Action::Connect(id), ctx);
                        }
                        "disconnect" => {
                            let id = self.tabs[self.active].conn_id.clone();
                            self.apply(Action::Disconnect(id), ctx);
                        }
                        "editors" => {
                            // two open consoles, one left open when DataBug last quit, one closed
                            let id = self.tabs[self.active].conn_id.clone();
                            for (title, sql) in [("Monthly revenue", "SELECT strftime('%Y-%m', ordered_at) AS month, SUM(total) AS revenue\nFROM orders GROUP BY 1 ORDER BY 1;"), ("Scratch", "SELECT * FROM products WHERE price > 100;")] {
                                let ti = self.open_console(&id, Some(sql.into()), ctx);
                                self.tabs[ti].title = title.into();
                            }
                            let ti = self.open_console(&id, Some("SELECT 1;".into()), ctx);
                            self.flush_editors(false);
                            self.close_tab(ti);
                            let next = self.editors.iter().map(|e| e.id).max().unwrap_or(0) + 100;
                            self.editors.push(SavedEditor { id: next, conn_id: id, title: "Low stock".into(), text: "SELECT name, stock FROM products WHERE stock < 10;".into(), schema: None, file_path: None, updated: now_secs().saturating_sub(3 * 3600) });
                            self.active = 0;
                        }
                        "usages" => {
                            // cursor on the alias `c`: its other uses are softly highlighted
                            let t = &mut self.tabs[self.active];
                            let at = DEMO_SQL.find("FROM customers c").map(|i| i + "FROM customers ".len()).unwrap_or(0);
                            t.editor.select(at..at);
                        }
                        "goto" => {
                            let t = &mut self.tabs[self.active];
                            t.editor.set_text("SELECT * FROM order_items WHERE order_id = 1;".into());
                            t.editor.goto = Some(16);
                        }
                        "tabmenu" => {
                            let id = self.tabs[self.active].conn_id.clone();
                            for _ in 0..3 {
                                self.open_console(&id, None, ctx);
                            }
                            self.active = 1;
                        }
                        "quiet" => {
                            let id = self.tabs[self.active].conn_id.clone();
                            self.apply(Action::SelectTop(id, "main".into(), "products".into()), ctx);
                        }
                        "project-new" => {
                            self.explorer.filter = "ord".into();
                            self.explorer.start_new_project();
                        }
                        "update-ui" => {
                            if let Ok(r) = crate::update::parse_release(r##"{"tag_name":"v0.2.0","html_url":"https://example.com","body":"Highlights:\n- Row editing: add, duplicate and delete rows in results\n- No automatic retries after a failed sign-in\n- Redesigned explorer header","assets":[]}"##) {
                                self.updates.available = Some(r);
                                self.updates.window = true;
                            }
                        }
                        "retry" => {
                            // a server that accepts and drops every connection, counting sign-in attempts
                            let port: u16 = std::env::var("DATABUG_SHOT_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(1);
                            let mut cfg = ConnectionConfig::new(DbKind::Postgres);
                            cfg.name = "Store (Postgres)".into();
                            cfg.host = "127.0.0.1".into();
                            cfg.port = port;
                            cfg.user = "app".into();
                            cfg.ssl = databug_core::SslMode::Disable;
                            let id = cfg.id.clone();
                            self.connections.push(cfg);
                            self.rebuild_virtuals();
                            self.open_console(&id, Some("SELECT 1;".into()), ctx);
                        }
                        "confirm" | "tx" | "edit" | "rows" | "rows-submit" => {
                            if let Some(t) = self.tabs.get_mut(self.active) {
                                let sql = match scene.as_str() {
                                    "rows" | "rows-submit" => "SELECT * FROM customers WHERE id <= 12;",
                                    "confirm" => "DELETE FROM order_items;",
                                    "tx" => "UPDATE products SET stock = stock - 1 WHERE id = 3;",
                                    _ => "SELECT * FROM products WHERE id <= 12;",
                                };
                                t.editor.set_text(sql.into());
                                t.editor.select(0..0);
                                t.manual_tx = scene == "tx";
                            }
                        }
                        "flow" | "error" => {
                            if let Some(t) = self.tabs.get_mut(self.active) {
                                if scene == "error" {
                                    t.editor.set_text("SELECT * FROM nope;\n\nDELETE FROM orders;\n".into());
                                    t.editor.select(0..0);
                                } else {
                                    t.editor.set_text(String::new());
                                }
                            }
                        }
                        "find" => {
                            if let Some(t) = self.tabs.get_mut(self.active) {
                                t.editor.select(0..0);
                                t.editor.open_find(true);
                                t.editor.find.query = "o.".into();
                                t.editor.find_step(true);
                                t.editor.find_step(true);
                            }
                        }
                        "multidb" => {
                            let sample = self.tabs[self.active].conn_id.clone();
                            let cat = self.catalog(&sample).cloned().unwrap_or_default();
                            let mut pg = ConnectionConfig::new(DbKind::Postgres);
                            pg.id = "pgdemo".into();
                            pg.name = "Warehouse".into();
                            pg.visible_databases = Some(vec!["analytics".into(), "billing".into()]);
                            let mut ms = ConnectionConfig::new(DbKind::MsSql);
                            ms.id = "msdemo".into();
                            ms.name = "Inventory (SQL Server)".into();
                            self.connections.push(pg.clone());
                            self.connections.push(ms);
                            self.rebuild_virtuals();
                            for id in ["pgdemo", "pgdemo@analytics", "pgdemo@billing"] {
                                self.catalogs.insert(id.into(), CatalogEntry { catalog: cat.clone(), generation: 1, loading: false, error: None });
                                self.refreshed.insert(id.into());
                            }
                            self.databases.insert("pgdemo".into(), DbList { names: ["analytics", "billing", "postgres", "staging", "warehouse"].map(String::from).to_vec(), current: "postgres".into(), loading: false, error: None });
                            self.disconnected.insert("msdemo".into());
                            self.explorer.open_key("c:pgdemo");
                            self.explorer.open_key("c:msdemo");
                            self.explorer.open_key("d:pgdemo:analytics");
                            self.explorer.open_key(format!("c:{sample}"));
                        }
                        "theme" => {
                            self.settings.theme = ThemeKind::Midnight;
                            self.theme_editor = true;
                        }
                        "assembly-new" | "assembly-props" | "assembly-delete" => {
                            // the SQL Server connection's assembly dialogs, on a sample
                            // assembly (nothing runs)
                            let id = self.connections.iter().find(|c| c.kind == DbKind::MsSql).or(self.connections.first()).map(|c| c.id.clone()).unwrap_or_default();
                            let o = databug_core::DbObject { name: "SalesTools".into(), kind: ObjectKind::Assembly, detail: "external access".into(), ident: "dbo".into(), table: Some(r"C:\clr\SalesTools.dll".into()) };
                            match self.screenshot.as_ref().map(|s| s.scene.clone()).as_deref() {
                                Some("assembly-new") => self.apply(Action::NewAssembly(id), ctx),
                                Some("assembly-props") => self.apply(Action::AssemblyProperties(id, o), ctx),
                                _ => self.apply(Action::Drop(id, "dbo".into(), vec![SourceRef::from_object(&o)]), ctx),
                            }
                        }
                        "settings-menu" => self.shot_menu = Some("settings"),
                        "theme-menu" => self.shot_menu = Some("theme"),
                        "pg-schemas" => {
                            let id = self.connections.first().map(|c| c.id.clone()).unwrap_or_default();
                            self.apply(Action::SetSchemas(id.clone(), Some(vec!["public".into(), "analytics".into(), "reporting".into()])), ctx);
                            self.explorer.open_key(format!("s:{id}:analytics"));
                            self.explorer.open_key(format!("s:{id}:reporting"));
                            self.explorer.request_picker(&id);
                        }
                        "console-in" => {
                            // "New query console" from a schema's menu: the SQL Server
                            // connection's sales schema (or the first connection's main)
                            let target = self.connections.iter().find(|c| c.kind == DbKind::MsSql).map(|c| (c.id.clone(), "sales")).or_else(|| self.connections.first().map(|c| (c.id.clone(), "main")));
                            if let Some((id, schema)) = target {
                                self.apply(Action::NewConsoleIn(id, schema.to_string()), ctx);
                            }
                        }
                        "drop" | "drop-one" | "drop-run" => {
                            // Drop… on the first connection's tables folder (drop-one:
                            // its first table; drop-run: confirmed, so the drop runs)
                            let target = self.connections.first().and_then(|c| {
                                let cat = self.catalog(&c.id)?;
                                let s = cat.schema(&cat.default_schema)?;
                                let refs: Vec<SourceRef> = s.tables.iter().filter(|t| t.kind == ObjectKind::Table).map(|t| SourceRef::relation(&t.name, t.kind)).collect();
                                Some((c.id.clone(), s.name.clone(), refs))
                            });
                            if let Some((id, schema, mut refs)) = target {
                                if scene == "drop-one" {
                                    refs.truncate(1);
                                }
                                self.apply(Action::Drop(id, schema, refs), ctx);
                                if scene == "drop-run" {
                                    if let Some(dd) = self.drop.take() {
                                        self.run_drop(dd, ctx);
                                    }
                                }
                            }
                        }
                        "ssh-dialog" => {
                            let mut cfg = ConnectionConfig::new(DbKind::Postgres);
                            cfg.name = "Orders (production)".into();
                            cfg.host = "localhost".into();
                            cfg.database = "orders".into();
                            cfg.user = "app".into();
                            cfg.ssh = Some(databug_core::SshTunnel { host: "bastion.example.com".into(), port: 22, user: "alex".into(), auth: databug_core::SshAuth::Key, key_path: "~/.ssh/id_ed25519".into() });
                            self.dialog = Some(ConnDialog::new(cfg, "secret".into(), false));
                        }
                        "ms-dialog" | "ms-dialog-integrated" => {
                            let mut cfg = ConnectionConfig::new(DbKind::MsSql);
                            cfg.name = "Store (SQL Server)".into();
                            cfg.host = "sql01.example.com".into();
                            cfg.database = "store".into();
                            cfg.ms_auth = if scene == "ms-dialog" { databug_core::MsAuth::WindowsCredentials } else { databug_core::MsAuth::WindowsIntegrated };
                            cfg.user = "EXAMPLE\\alex".into();
                            cfg.trust_server_cert = true;
                            let mut d = ConnDialog::new(cfg, "secret".into(), false);
                            d.known_schemas = ["dbo", "sales", "inventory", "reporting", "staging", "archive"].map(String::from).to_vec();
                            d.default_schema = "dbo".into();
                            d.cfg.visible_schemas = Some(vec!["dbo".into(), "sales".into(), "inventory".into()]);
                            self.dialog = Some(d);
                        }
                        "dialog" | "dialog-engines" => {
                            let mut cfg = ConnectionConfig::new(DbKind::Postgres);
                            cfg.host = "db.internal.example.com".into();
                            cfg.user = "analyst".into();
                            cfg.database = "warehouse".into();
                            cfg.production = true;
                            cfg.color = [247, 84, 100];
                            let mut d = ConnDialog::new(cfg, "secret".into(), true);
                            d.open_engines = scene == "dialog-engines";
                            self.dialog = Some(d);
                        }
                        _ => {
                            if let Some(t) = self.tabs.get_mut(self.active) {
                                let mut text = DEMO_SQL.to_string();
                                text.push_str("\nSELECT p.name, p.\nFROM products p\nWHERE p.price > 100;\n");
                                let cursor = text.find("p.\nFROM").unwrap() + 2;
                                t.editor.set_text(text);
                                t.editor.select(cursor..cursor);
                            }
                        }
                    }
                }

            }
            2 if plan.scene == "perf" && plan.wait_frames < 400 => {
                let f = plan.wait_frames as f32;
                let y = 160.0 + (f * 7.0) % 260.0;
                ctx.input_mut(|i| {
                    i.events.push(egui::Event::PointerMoved(egui::pos2(110.0, y)));
                    if plan.wait_frames % 20 == 10 {
                        i.events.push(egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, if (plan.wait_frames / 40) % 2 == 0 { -120.0 } else { 120.0 }), modifiers: Modifiers::NONE });
                    }
                });
            }
            2 if plan.scene == "flow" && plan.wait_frames < 60 => {
                let f = plan.wait_frames;
                let key = |k: Key, m: Modifiers| egui::Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers: m };
                let ev = match f {
                    5 => Some(egui::Event::Text("SELECT * FROM cu".into())),
                    9 => Some(key(Key::Enter, Modifiers::NONE)),
                    12 => Some(egui::Event::Text(" c WHERE c.".into())),
                    15 => Some(egui::Event::Text("ci".into())),
                    18 => Some(key(Key::Enter, Modifiers::NONE)),
                    21 => Some(egui::Event::Text(" = 'Macon'".into())),
                    24 => Some(key(Key::Enter, Modifiers::COMMAND)),
                    _ => None,
                };
                if let Some(ev) = ev {
                    ctx.input_mut(|i| i.events.push(ev));
                }
            }
            2 if plan.scene == "retry" && plan.wait_frames == 40 => {
                // every automatic path that used to sign in again
                let id = self.connections.last().map(|c| c.id.clone()).unwrap_or_default();
                self.apply(Action::Refresh(id.clone()), ctx);
                self.apply(Action::LoadDatabases(id.clone()), ctx);
                self.apply(Action::NewConsole(id.clone()), ctx);
                self.open_db_search(Some("orders".into()));
                self.explorer.open_key(format!("c:{id}"));
            }
            2 if matches!(plan.scene.as_str(), "rows" | "rows-submit") && plan.wait_frames == 20 => {
                if let Some(v) = self.tabs.get_mut(self.active).and_then(|t| t.results.get_mut(0)) {
                    if plan.scene == "rows" {
                        v.toggle_delete(&[2u32].into());
                    }
                    v.set_cell(4, 1, Some("Riley Vance-Hart".into()));
                    v.add_row(None);
                    let n = v.row_count() as u32 - 1;
                    v.set_cell(n, 1, Some("Quinn Avery".into()));
                    v.set_cell(n, 2, Some("quinn@example.com".into()));
                    v.set_cell(n, 3, Some("Savannah".into()));
                    v.select_rows(&[5, 6]);
                    if plan.scene == "rows-submit" {
                        if let Ok(stmts) = v.update_statements() {
                            eprintln!("rows: {}", stmts.join(";\n      "));
                            let tab_id = self.tabs[self.active].id;
                            let stmts = stmts.into_iter().map(|s| (s, 0..0)).collect();
                            self.check_and_dispatch(tab_id, stmts, None, Some(0), ctx);
                        }
                    }
                }
            }
            2 if plan.scene == "rows-submit" && plan.wait_frames == 45 => {
                if let Some(t) = self.tabs.get_mut(self.active) {
                    t.editor.set_text("SELECT id, name, email, city FROM customers WHERE id <= 4 OR name = 'Quinn Avery' OR id = 5;".into());
                    t.editor.select(0..0);
                }
                ctx.input_mut(|i| i.events.push(egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::COMMAND }));
            }
            2 if matches!(plan.scene.as_str(), "error" | "confirm" | "tx" | "edit" | "rows" | "rows-submit") && plan.wait_frames == 5 => {
                ctx.input_mut(|i| i.events.push(egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::COMMAND }));
            }
            2 if plan.scene == "edit" && plan.wait_frames == 20 => {
                // edit two cells the way a double-click would, then submit
                if let Some(t) = self.tabs.get_mut(self.active) {
                    if let Some(v) = t.results.get_mut(0) {
                        v.set_cell(1, 2, Some("Copper wire 2 (edited)".into()));
                        v.set_cell(2, 5, Some("999".into()));
                        if let Ok(stmts) = v.update_statements() {
                            let r = 0..0;
                            let tab_id = t.id;
                            let stmts = stmts.into_iter().map(|s| (s, r.clone())).collect();
                            self.check_and_dispatch(tab_id, stmts, None, Some(0), ctx);
                        }
                    }
                }
            }
            2 if plan.scene == "edit" && plan.wait_frames == 35 => {
                ctx.input_mut(|i| i.events.push(egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::COMMAND }));
            }
            2 if (plan.scene == "rename" || plan.scene == "rename-apply") && plan.wait_frames == 4 => {
                let apply = plan.scene == "rename-apply";
                self.start_rename_from_editor();
                if let Some(r) = self.rename.as_mut() {
                    r.new_name = "amount".into();
                }
                if apply {
                    self.apply_rename(ctx);
                }
            }
            2 if (plan.scene == "pg-compare" || plan.scene == "compare") && plan.wait_frames < 400 && !compare_done => {
                plan.wait_frames = plan.wait_frames.min(5);
            }
            2 if plan.wait_frames == 20 && plan.scene == "couch-edit" => {
                if let Some(d) = self.tabs.get_mut(self.active).and_then(|t| t.results.first_mut()).and_then(|r| r.docs.as_mut()) {
                    d.begin_edit();
                }
            }
            2 if plan.wait_frames == 4 && plan.scene == "redis" => {
                // type a command whose last argument is a hash field and complete it
                if let Some(t) = self.tabs.get_mut(self.active) {
                    let text = format!("{}\nHGET user:1 ", t.editor.text);
                    let end = text.len();
                    t.editor.set_text(text);
                    t.editor.cursor = end;
                    t.editor.complete_now = true;
                }
            }
            2 if plan.wait_frames == 4 && (plan.scene == "main" || plan.scene == "light") => {
                // open completion the way Ctrl+Space would (directly, so a stray
                // key press while the window is up can't change the shot)
                if let Some(t) = self.tabs.get_mut(self.active) {
                    t.editor.complete_now = true;
                }
            }
            2 if plan.wait_frames > match plan.scene.as_str() { "flow" | "edit" | "csv-run" | "table-exec" | "rename-apply" | "edit-object" | "rows" | "rows-submit" | "retry" => 70, "pg-compare" | "compare" => 30, "couch-docs" | "couch-fields" | "couch-edit" => 60, "perf" => 400, _ => 14 } && self.tabs.get(self.active).map(|t| t.running.is_none()).unwrap_or(true) => {
                plan.step = 3;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            }
            3 => {
                let shot = ctx.input(|i| {
                    i.events.iter().find_map(|e| match e {
                        egui::Event::Screenshot { image, .. } => Some(image.clone()),
                        _ => None,
                    })
                });
                if let Some(img) = shot {
                    if let Err(e) = save_png(&plan.path, &img) {
                        eprintln!("screenshot: {e}");
                    } else {
                        eprintln!("screenshot saved to {}", plan.path.display());
                    }
                    if let Some(b) = rss_bytes() {
                        eprintln!("resident memory: {} MB", b / (1024 * 1024));
                    }
                    if std::env::var_os("DATABUG_SHOT_REPORT").is_some() {
                        if let Some(t) = self.tabs.get(self.active) {
                            eprintln!("== active tab: {}\n{}", t.title, t.editor.text);
                            for l in &t.output {
                                eprintln!("   output: {}", l.text);
                            }
                            if let Some(e) = self.catalogs.get(&t.conn_id) {
                                for (s, tb) in e.catalog.tables() {
                                    eprintln!("   table {}.{}: {}", s.name, tb.name, tb.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", "));
                                }
                            }
                        }
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            _ => {}
        }
    }
}

fn ds_conn(ds: &Option<DbSearch>) -> String {
    ds.as_ref().map(|d| d.conn_id.clone()).unwrap_or_default()
}

/// Plain-text search (not a pattern), optionally case-sensitive.
fn search_regex(q: &str, case: bool) -> Option<regex::Regex> {
    let q = q.trim();
    if q.is_empty() {
        return None;
    }
    regex::RegexBuilder::new(&regex::escape(q)).case_insensitive(!case).build().ok()
}

fn human_bytes(b: usize) -> String {
    if b < 1024 * 1024 {
        format!("{:.0} KB", b as f64 / 1024.0)
    } else {
        format!("{:.1} MB", b as f64 / (1024.0 * 1024.0))
    }
}

fn save_png(path: &std::path::Path, img: &egui::ColorImage) -> anyhow::Result<()> {
    let f = std::fs::File::create(path)?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(f), img.size[0] as u32, img.size[1] as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header()?;
    w.write_image_data(img.as_raw())?;
    Ok(())
}

impl DataBugApp {
    /// Apply the "Text size" setting as egui's zoom factor, and keep the
    /// setting in step when the user zooms with Ctrl/⌘ +, − or 0.
    fn sync_zoom(&mut self, ctx: &egui::Context) {
        let want = self.settings.ui_scale.clamp(0.7, 2.0);
        let current = ctx.zoom_factor();
        match self.applied_zoom {
            Some(applied) if (applied - want).abs() < 0.001 && (current - applied).abs() > 0.001 => {
                // changed from the keyboard
                let z = (current.clamp(0.7, 2.0) * 100.0).round() / 100.0;
                self.settings.ui_scale = z;
                self.applied_zoom = Some(z);
                if (z - current).abs() > 0.001 {
                    ctx.set_zoom_factor(z);
                }
                self.store.save_settings(&self.settings);
            }
            Some(applied) if (applied - want).abs() < 0.001 => {}
            _ => {
                ctx.set_zoom_factor(want);
                self.applied_zoom = Some(want);
            }
        }
    }
}

impl eframe::App for DataBugApp {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        // painted corners: outside them the window is see-through
        if painted_corners() {
            [0.0; 4]
        } else {
            visuals.panel_fill.to_normalized_gamma_f32()
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            let focused = ctx.memory(|m| m.has_focus(tab.editor.id));
            tab.editor.set_literal_quotes(self.settings.literal_quotes);
            tab.editor.rewrite_quote_events(&mut raw_input.events, focused);
        }
        let line = ctx.options(|o| o.line_scroll_speed);
        let page = raw_input.screen_rect.map(|r| r.height()).unwrap_or(600.0);
        raw_input.events = immediate_wheel(std::mem::take(&mut raw_input.events), line, page);
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let frame_start = Instant::now();
        self.update_inner(ctx, frame);
        if let Some(stats) = self.frame_stats.as_mut() {
            stats.record(frame_start.elapsed(), frame.info().cpu_usage);
        }
    }
}

/// `DATABUG_FRAME_STATS=1`: print how long frames take, every 120 frames.
#[derive(Default)]
struct FrameStats {
    update_ms: Vec<f32>,
    cpu_ms: Vec<f32>,
}

/// Mouse wheels (most Windows and Linux mice) report whole lines, and egui
/// glides those over about a fifth of a second, so lists and the editor trail
/// the wheel. Trackpads report small pixel steps that egui applies at once.
/// Turn each wheel step into pixel steps that small, so a notch scrolls the
/// same distance but lands in the same frame.
fn immediate_wheel(events: Vec<egui::Event>, line: f32, page: f32) -> Vec<egui::Event> {
    // egui applies pixel steps shorter than 8 points right away
    const STEP: f32 = 7.5;
    let mut out = Vec::with_capacity(events.len());
    for e in events {
        match e {
            egui::Event::MouseWheel { unit: unit @ (egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page), delta, modifiers } => {
                let delta = delta * if unit == egui::MouseWheelUnit::Line { line } else { page };
                let n = (delta.length() / STEP).ceil().clamp(1.0, 2000.0) as usize;
                for _ in 0..n {
                    out.push(egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: delta / n as f32, modifiers });
                }
            }
            e => out.push(e),
        }
    }
    out
}

impl FrameStats {
    fn record(&mut self, update: Duration, cpu: Option<f32>) {
        self.update_ms.push(update.as_secs_f32() * 1000.0);
        if let Some(c) = cpu {
            self.cpu_ms.push(c * 1000.0);
        }
        if self.update_ms.len() >= 120 {
            let stat = |v: &mut Vec<f32>| {
                v.sort_by(f32::total_cmp);
                let n = v.len().max(1);
                (v.iter().sum::<f32>() / n as f32, v.get(n * 95 / 100).copied().unwrap_or(0.0), v.last().copied().unwrap_or(0.0))
            };
            let (ua, u95, umax) = stat(&mut self.update_ms);
            let (ca, c95, cmax) = stat(&mut self.cpu_ms);
            eprintln!("frames: update avg {ua:.2} ms p95 {u95:.2} max {umax:.2} | cpu (update+tessellate) avg {ca:.2} p95 {c95:.2} max {cmax:.2}");
            self.update_ms.clear();
            self.cpu_ms.clear();
        }
    }
}

impl DataBugApp {
    fn update_inner(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let p = self.palette();
        let key = (theme::fingerprint(&p), self.settings.theme.is_dark(), self.settings.code_font_size);
        if self.applied_theme != Some(key) {
            theme::apply(ctx, &p, key.1, key.2);
            self.applied_theme = Some(key);
        }
        let fonts = (self.settings.ui_font.clone(), self.settings.code_font.clone());
        if self.applied_fonts.as_ref() != Some(&fonts) {
            for e in theme::install_fonts(ctx, &fonts.0, &fonts.1) {
                self.toast(e);
            }
            self.applied_fonts = Some(fonts);
        }
        if self.theme_dirty && !ctx.input(|i| i.pointer.any_down()) {
            self.store.save_settings(&self.settings);
            self.theme_dirty = false;
        }
        self.sync_zoom(ctx);
        self.pump_events(ctx);
        let closing = ctx.input(|i| i.viewport().close_requested());
        self.flush_editors(closing);
        if closing {
            self.disconnect_all();
        }
        if let Some(id) = self.reopen_request.take() {
            self.reopen_editor(id, ctx);
        }
        self.poll_updates(ctx);
        // a save to disk failed (full disk, permissions): say so once
        if let Some(e) = self.store.take_error() {
            if !self.toasts.iter().any(|t| t.text == e) {
                self.toast(e);
            }
        }
        self.drive_screenshot(ctx);
        self.drive_demo(ctx);
        self.shortcuts(ctx);
        if self.tabs.iter().any(|t| t.running.is_some()) {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        // rounded outer corners on the title and status bars, the only panels
        // that reach the window's corners (square when maximized)
        let r = if painted_corners() && !ctx.input(|i| i.viewport().maximized.unwrap_or(false) || i.viewport().fullscreen.unwrap_or(false)) { WINDOW_RADIUS } else { 0 };
        // the animated themes' moving background, under the see-through panels
        crate::backdrop::paint(ctx, self.settings.theme, r);
        egui::TopBottomPanel::top("toolbar")
            .exact_height(top_bar_height())
            .frame(egui::Frame::new().fill(p.canvas).inner_margin(Margin::symmetric(10, 2)).corner_radius(CornerRadius { nw: r, ne: r, sw: 0, se: 0 }))
            .show(ctx, |ui| self.toolbar(ui, &p, ctx));
        egui::TopBottomPanel::bottom("status")
            .exact_height(24.0)
            .frame(egui::Frame::new().fill(p.canvas).inner_margin(Margin::symmetric(14, 2)).corner_radius(CornerRadius { nw: 0, ne: 0, sw: r, se: r }))
            .show(ctx, |ui| self.status_bar(ui, &p));
        if r > 0 {
            // a thin outline around the whole window, as other windows have
            let screen = ctx.screen_rect();
            ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("window-outline"))).rect_stroke(screen, CornerRadius::same(r), Stroke::new(1.0_f32, p.border), egui::StrokeKind::Inside);
        }

        // panels fill the window edge to edge, divided by 1 px border lines
        let island = egui::Frame::new().fill(p.island).inner_margin(Margin::same(8));
        let mut actions = Vec::new();
        let width = self.settings.explorer_width;
        let visible = self.visible_connections();
        let (connected, connecting): (HashSet<String>, HashSet<String>) = {
            let mut a = HashSet::new();
            let mut b = HashSet::new();
            for c in &self.connections {
                let (live, pending) = self.liveness(&c.id);
                if live {
                    a.insert(c.id.clone());
                }
                if pending {
                    b.insert(c.id.clone());
                }
            }
            (a, b)
        };
        let views: HashMap<String, CatalogView<'_>> = self
            .catalogs
            .iter()
            .map(|(k, e)| (k.clone(), CatalogView { catalog: &e.catalog, generation: e.generation, loading: e.loading, error: e.error.as_deref(), age: if e.catalog.introspected_at > 0 { ago(e.catalog.introspected_at) } else { String::new() } }))
            .collect();
        let mut console_pick: Option<ConsolePick> = None;
        let groups = self.console_groups(&p);
        // the title bar's toggles: which views show
        let shown = self.settings.views;
        let show_left = shown.explorer || shown.consoles;
        let side = egui::SidePanel::left("explorer")
            .resizable(true)
            .default_width(width)
            .width_range(180.0..=520.0)
            .frame(egui::Frame::new().fill(p.island))
            .show_separator_line(true)
            .show_animated(ctx, show_left, |ui| {
                // inline (a macro, not a closure) so it borrows only the fields it uses
                macro_rules! explorer {
                    ($ui:expr) => {
                        island.show($ui, |ui| {
                            ui.set_min_height(ui.available_height());
                            let cx = ExplorerCtx { connected: &connected, connecting: &connecting, disconnected: &self.disconnected, failed: &self.failed, databases: &self.databases, projects: &self.projects, current_project: self.settings.current_project.as_deref() };
                            let mut acts = crate::explorer::show(ui, &p, &mut self.explorer, &self.logos, &visible, &views, &cx);
                            // don't start another refresh while one is loading
                            acts.retain(|a| match a {
                                Action::Refresh(id) => !views.get(id).map(|e| e.loading).unwrap_or(false),
                                _ => true,
                            });
                            actions.extend(acts);
                        })
                    };
                }
                match (shown.explorer, shown.consoles) {
                    // the Consoles panel at the bottom of the column, under the explorer
                    (true, true) => {
                        let h = ui.available_height();
                        egui::TopBottomPanel::bottom("consoles")
                            .resizable(true)
                            .default_height((h * 0.3).max(140.0))
                            .height_range(80.0..=(h - 180.0).max(100.0))
                            .frame(egui::Frame::new())
                            .show_separator_line(true)
                            .show_inside(ui, |ui| {
                                island.show(ui, |ui| {
                                    ui.set_min_size(ui.available_size());
                                    console_pick = consoles_panel(ui, &p, &self.logos, &groups);
                                });
                            });
                        egui::CentralPanel::default().frame(egui::Frame::new()).show_inside(ui, |ui| {
                            explorer!(ui);
                        });
                    }
                    (true, false) => {
                        explorer!(ui);
                    }
                    _ => {
                        island.show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            console_pick = consoles_panel(ui, &p, &self.logos, &groups);
                        });
                    }
                }
            });
        drop(views);
        match console_pick {
            Some(ConsolePick::Activate(i)) => {
                if i < self.tabs.len() {
                    self.active = i;
                    self.tabs[i].editor.focus();
                }
            }
            Some(ConsolePick::Open(id)) => self.reopen_request = Some(id),
            Some(ConsolePick::Delete(id)) => self.delete_saved_editor(id),
            Some(ConsolePick::Close(tabs)) => self.close_tabs(tabs),
            Some(ConsolePick::DeleteOpen(i)) => {
                if let Some(doc) = self.tabs.get(i).map(|t| t.doc) {
                    self.close_tabs(vec![i]);
                    self.delete_saved_editor(doc);
                }
            }
            Some(ConsolePick::DeleteAll(id)) => self.console_delete = Some(id),
            Some(ConsolePick::Toggle(id)) => ctx.data_mut(|d| {
                let set: &mut HashSet<String> = d.get_temp_mut_or_default(egui::Id::new("consoles-collapsed"));
                if !set.remove(&id) {
                    set.insert(id);
                }
            }),
            None => {}
        }
        if let Some(side) = side {
            let w = side.response.rect.width();
            if (w - self.settings.explorer_width).abs() > 4.0 && !ctx.input(|i| i.pointer.any_down()) {
                self.settings.explorer_width = w;
                self.store.save_settings(&self.settings);
            }
        }

        egui::CentralPanel::default().frame(egui::Frame::new().fill(p.island)).show(ctx, |ui| {
            if self.tabs.is_empty() {
                island.show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    actions.extend(self.welcome(ui, &p));
                });
                return;
            }
            if self.tabs.get(self.active).map(|t| t.tool.is_some()).unwrap_or(false) {
                island.show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    let (select, close, _, file_action) = self.tab_strip(ui, &p);
                    if let Some(i) = select {
                        self.active = i;
                    }
                    if !close.is_empty() {
                        self.close_tabs(close);
                        return;
                    }
                    if let Some(fa) = file_action {
                        self.handle_tab_file_action(fa, ctx);
                    }
                    ui.add_space(4.0);
                    self.tool_ui(ui, &p, ctx);
                });
                return;
            }
            let h = ui.available_height();
            if shown.editor && shown.results {
                egui::TopBottomPanel::bottom("results")
                    .resizable(true)
                    .default_height(h * 0.45)
                    .height_range(120.0..=(h - 140.0).max(160.0))
                    .frame(egui::Frame::new())
                    .show_separator_line(true)
                    .show_inside(ui, |ui| {
                        island.show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            self.bottom_panel(ui, &p, ctx);
                        });
                    });
            }
            egui::CentralPanel::default().frame(egui::Frame::new()).show_inside(ui, |ui| {
                island.show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    let (select, close, new_tab, file_action) = self.tab_strip(ui, &p);
                    if let Some(i) = select {
                        self.active = i;
                        self.tabs[i].editor.focus();
                    }
                    if new_tab {
                        if let Some(id) = self.tabs.get(self.active).map(|t| t.conn_id.clone()) {
                            actions.push(Action::NewConsole(id));
                        }
                    }
                    if let Some(fa) = file_action {
                        self.handle_tab_file_action(fa, ctx);
                    }
                    ui.add_space(2.0);
                    if !close.is_empty() {
                        self.close_tabs(close);
                    }
                    if !shown.editor {
                        // the editor is hidden: the results (or a note) fill the space
                        if shown.results {
                            self.bottom_panel(ui, &p, ctx);
                        } else {
                            ui.add_space(40.0);
                            ui.vertical_centered(|ui| {
                                ui.label(RichText::new("The editor and the results are hidden").color(p.muted));
                                ui.label(RichText::new("Show them with the toggles in the middle of the top bar").size(12.0).color(p.faint));
                            });
                        }
                        return;
                    }
                    // the run bar sits on its own slightly raised strip, for depth
                    egui::Frame::new()
                        .fill(p.island.lerp_to_gamma(p.raised, 0.55))
                        .stroke(Stroke::new(1.0_f32, p.border.gamma_multiply(0.6)))
                        .corner_radius(CornerRadius::same(7))
                        .inner_margin(Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            self.editor_bar(ui, &p, ctx);
                        });
                    ui.add_space(6.0);
                    let mut goto = None;
                    let mut editor_request = None;
                    if let Some(tab) = self.tabs.get_mut(self.active) {
                        let entry = self.catalogs.get(&tab.conn_id);
                        let gen = entry.map(|e| e.generation).unwrap_or(0);
                        // the connection's other databases (shown in the explorer), by
                        // name, for completing db.schema.table
                        let base = ConnectionConfig::base_id(&tab.conn_id).to_string();
                        let base_db = self.databases.get(&base).map(|d| d.current.clone()).filter(|d| !d.is_empty()).or_else(|| self.connections.iter().find(|c| c.id == base).map(|c| c.effective_database()).filter(|d| !d.is_empty()));
                        let others: Vec<(String, &Catalog)> = self
                            .catalogs
                            .iter()
                            .filter(|(k, _)| ConnectionConfig::base_id(k) == base)
                            .filter_map(|(k, e)| {
                                let db = match k.split_once('@') {
                                    Some((_, db)) => db.to_string(),
                                    None => base_db.clone()?,
                                };
                                Some((db, &e.catalog))
                            })
                            .collect();
                        tab.editor.set_literal_quotes(self.settings.literal_quotes);
                        tab.editor.show(ui, &p, entry.map(|e| &e.catalog), &others, gen, self.settings.auto_complete, self.settings.code_font_size);
                        if let Some(q) = tab.editor.search_database.take() {
                            actions.push(Action::SearchDatabase);
                            self.pending_search = Some(q);
                        }
                        goto = tab.editor.goto.take();
                        editor_request = tab.editor.request.take();
                    }
                    if let Some(at) = goto {
                        let ti = self.active;
                        actions.extend(self.goto_definition(ti, at));
                    }
                    match editor_request {
                        Some(crate::editor::EditorRequest::Run) => self.request_run(false, None, ctx),
                        Some(crate::editor::EditorRequest::RunScript) => self.request_run(true, None, ctx),
                        Some(crate::editor::EditorRequest::Format) => self.format_active(),
                        None => {}
                    }
                });
            });
        });

        for a in actions {
            if matches!(a, Action::SearchDatabase) {
                let q = self.pending_search.take();
                self.open_db_search(q);
                continue;
            }
            self.apply(a, ctx);
        }
        self.db_search_window(ctx, &p);
        self.update_window(ctx, &p);
        self.theme_window(ctx, &p);
        self.confirm_window(ctx, &p);
        self.console_delete_window(ctx, &p);
        self.dialog_window(ctx, &p);
        self.modal_windows(ctx, &p);
        self.toasts(ctx, &p);
        if custom_window_frame() {
            edge_resize(ctx);
        }
    }
}

fn resolve_atomic_target(path: &std::path::Path) -> std::path::PathBuf {
    let is_symlink = std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if !is_symlink {
        return path.to_path_buf();
    }
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return resolved;
    }
    if let Ok(link) = std::fs::read_link(path) {
        if link.is_absolute() {
            return link;
        }
        if let Some(parent) = path.parent() {
            return parent.join(link);
        }
        return link;
    }
    path.to_path_buf()
}

fn write_file_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let target = resolve_atomic_target(path);
    let perms = std::fs::metadata(&target).ok().map(|m| m.permissions());
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = target.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        std::fs::write(&tmp, bytes)?;
        if let Some(perms) = perms {
            std::fs::set_permissions(&tmp, perms)?;
        }
        std::fs::rename(&tmp, &target)
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

#[test]
fn write_file_atomic_preserves_symlink_and_permissions() {
    let dir = std::env::temp_dir().join(format!("databug-atomic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("target.sql");
    std::fs::write(&target, b"SELECT 1;").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.join("link.sql");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_file_atomic(&link, b"SELECT 2;").unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "SELECT 2;");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[cfg(not(unix))]
    {
        write_file_atomic(&target, b"SELECT 2;").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "SELECT 2;");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
    fn wheel_lines_become_small_steps() {
        let m = egui::Modifiers::NONE;
        let e = vec![egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: egui::vec2(0.0, -1.0), modifiers: m }, egui::Event::PointerGone];
        let out = crate::app::immediate_wheel(e, 40.0, 600.0);
        assert!(matches!(out.last(), Some(egui::Event::PointerGone)));
        let steps: Vec<egui::Vec2> = out.iter().filter_map(|e| if let egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta, .. } = e { Some(delta.to_owned()) } else { None }).collect();
        assert_eq!(steps.len(), 6);
        assert!(steps.iter().all(|d| d.length() < 8.0));
        assert!((steps.iter().map(|d| d.y).sum::<f32>() + 40.0).abs() < 0.01);
        // trackpad steps pass through untouched
        let px = vec![egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, 30.0), modifiers: m }];
        assert_eq!(crate::app::immediate_wheel(px.clone(), 40.0, 600.0), px);
    }



enum FixAction {
    None,
    Ask,
    Dismiss,
    Replace(String),
    Copy(String),
}

/// The card above the Output log for the last failed statement: a *Fix with
/// Claude* button, Claude at work, or its corrected statement.
fn fix_card(ui: &mut egui::Ui, p: &Palette, fix: &crate::ai::Fix) -> FixAction {
    let mut act = FixAction::None;
    egui::Frame::new().fill(p.raised).stroke(Stroke::new(1.0_f32, p.border)).corner_radius(CornerRadius::same(6)).inner_margin(Margin::symmetric(10, 8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(RichText::new("Claude").strong());
            if fix.rx.is_some() || fix.pending {
                ui.spinner();
                ui.label(RichText::new("Looking at the error…").color(p.muted));
            } else if fix.result.is_none() {
                ui.label(RichText::new("can suggest a fix for this error").color(p.muted));
                if ui.button("Fix with Claude").on_hover_text("Sends the statement, the error and the names and types of the tables it uses (no row data)").clicked() {
                    act = FixAction::Ask;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("✕").on_hover_text("Dismiss").clicked() {
                    act = FixAction::Dismiss;
                }
            });
        });
        match &fix.result {
            Some(Ok((code, notes))) => {
                if !notes.is_empty() {
                    ui.label(RichText::new(notes).size(12.0).color(p.muted));
                }
                ui.add(egui::TextEdit::multiline(&mut code.as_str()).font(FontId::monospace(12.5)).desired_rows(1).desired_width(f32::INFINITY));
                ui.horizontal(|ui| {
                    if ui.button("Replace statement").on_hover_text("Put the fix in place of the failed statement (Ctrl/⌘ + Z undoes it); it doesn't run").clicked() {
                        act = FixAction::Replace(code.clone());
                    }
                    if ui.button("Copy").clicked() {
                        act = FixAction::Copy(code.clone());
                    }
                    if ui.button("Ask again").clicked() {
                        act = FixAction::Ask;
                    }
                });
            }
            Some(Err(e)) => {
                crate::theme::error_text(ui, p, e, 12.0);
                if ui.button("Try again").clicked() {
                    act = FixAction::Ask;
                }
            }
            None => {}
        }
    });
    ui.add_space(6.0);
    act
}

/// Put Claude's fix in place of the failed statement, found again if the
/// text moved since it ran. False when the statement is no longer there.
fn apply_fix(editor: &mut Editor, fix: &crate::ai::Fix, code: &str) -> bool {
    let at = if editor.text.get(fix.range.clone()) == Some(fix.stmt.as_str()) { Some(fix.range.clone()) } else { editor.text.find(&fix.stmt).map(|i| i..i + fix.stmt.len()) };
    let Some(r) = at else { return false };
    editor.replace_range(r, code);
    editor.focus();
    true
}

fn auto_insert_toast(what: &str, notes: &str) -> String {
    let first = notes.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    if first.is_empty() { format!("{what} (Ctrl/⌘ + Z undoes it)") } else { format!("{what} (Ctrl/⌘ + Z undoes it). {first}") }
}

#[test]
fn claude_fix_replaces_the_failed_statement_even_after_it_moved() {
    let fix = |stmt: &str, range: Range<usize>| crate::ai::Fix::new(stmt.into(), range, "err".into(), false);
    let mut ed = Editor::new(egui::Id::new("t"), "SELECT 1;\nselect emial from c;\n".into(), Dialect::Postgres);
    assert!(apply_fix(&mut ed, &fix("select emial from c", 10..29), "select email from c"));
    assert_eq!(ed.text, "SELECT 1;\nselect email from c;\n");
    // typed above it since it ran: found by its text
    let mut ed = Editor::new(egui::Id::new("t"), "-- new\nSELECT 1;\nselect emial from c;\n".into(), Dialect::Postgres);
    assert!(apply_fix(&mut ed, &fix("select emial from c", 10..29), "select email from c"));
    assert!(ed.text.contains("select email from c;"));
    // edited away: left alone
    assert!(!apply_fix(&mut ed, &fix("select nope", 0..11), "x"));
    assert_eq!(auto_insert_toast("Done", "\nTypo in email.\nMore"), "Done (Ctrl/⌘ + Z undoes it). Typo in email.");
}
