//! Everything DataBug keeps on disk. Connections and settings are plain JSON
//! (safe to commit to Git); passwords go to the OS keychain; catalogs and
//! history live in the data directory.

use crate::theme::ThemeKind;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use databug_core::{Catalog, ConnectionConfig};

/// A console's text, kept so it can be reopened after its tab is closed
/// (and after DataBug restarts). Empty consoles aren't kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedEditor {
    pub id: u64,
    pub conn_id: String,
    pub title: String,
    pub text: String,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub file_path: Option<PathBuf>,
    /// Unix seconds of the last change.
    pub updated: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: ThemeKind,
    pub code_font_size: f32,
    /// The interface's font: a built-in font (`builtin:…`) or a font file's
    /// path. Empty = Inter.
    pub ui_font: String,
    /// The editor's and grid's font, as `ui_font`. Empty = JetBrains Mono.
    pub code_font: String,
    /// Interface zoom: 1.0 = 100%. Scales all text and controls.
    #[serde(default = "one")]
    pub ui_scale: f32,
    pub row_limit: usize,
    pub explorer_width: f32,
    pub auto_complete: bool,
    /// Type `'` and `"` directly when the keyboard layout makes those keys
    /// dead (US-International, for example). On by default on Linux, where
    /// the input method would compose or cancel the next key; with it on, the
    /// next key is typed plainly, so dead-key accents need AltGr or another
    /// dead key.
    #[serde(default = "literal_quotes_default")]
    pub literal_quotes: bool,
    /// Send a statement that fails to Claude (Claude Code) for a fix.
    #[serde(default)]
    pub ai_on_error: bool,
    /// Put Claude's answers in the console as they arrive, without a click.
    #[serde(default)]
    pub ai_auto_insert: bool,
    /// Color overrides per theme: theme → (color key → RGB).
    pub custom_colors: BTreeMap<String, BTreeMap<String, [u8; 3]>>,
    /// Project shown in the explorer; `None` shows every connection.
    pub current_project: Option<String>,
    /// Look for a newer release on GitHub at startup and once a day.
    #[serde(default = "yes")]
    pub check_updates: bool,
    /// Unix seconds of the last update check.
    pub last_update_check: u64,
    /// A release the user chose to skip (its tag).
    pub skipped_version: Option<String>,
    /// Which views show, from the toggles in the title bar.
    #[serde(default)]
    pub views: Views,
}

/// The views the title bar's toggles show or hide.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Views {
    /// The database explorer.
    #[serde(default = "yes")]
    pub explorer: bool,
    /// The console editor.
    #[serde(default = "yes")]
    pub editor: bool,
    /// The Consoles panel.
    #[serde(default = "yes")]
    pub consoles: bool,
    /// Results, output and history.
    #[serde(default = "yes")]
    pub results: bool,
}

impl Default for Views {
    fn default() -> Self {
        Views { explorer: true, editor: true, consoles: true, results: true }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: ThemeKind::Dark,
            code_font_size: 13.5,
            ui_font: String::new(),
            code_font: String::new(),
            ui_scale: 1.0,
            row_limit: 10_000,
            explorer_width: 270.0,
            auto_complete: true,
            // Linux input methods compose the quote keys into accents or
            // cancel both characters; Windows already prints both.
            literal_quotes: cfg!(target_os = "linux"),
            ai_on_error: false,
            ai_auto_insert: false,
            custom_colors: BTreeMap::new(),
            current_project: None,
            check_updates: true,
            last_update_check: 0,
            skipped_version: None,
            views: Views::default(),
        }
    }
}

impl Settings {
    pub fn theme_key(&self) -> String {
        format!("{:?}", self.theme)
    }

    pub fn overrides(&self) -> BTreeMap<String, [u8; 3]> {
        self.custom_colors.get(&self.theme_key()).cloned().unwrap_or_default()
    }
}

/// A named set of connections. The explorer shows the connections of the
/// current project, in the project's order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub connections: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub at: u64,
    pub connection: String,
    pub sql: String,
    pub ms: u64,
    pub ok: bool,
}

pub struct Store {
    config_dir: PathBuf,
    data_dir: PathBuf,
    /// Passwords for this session when the keychain isn't available or the
    /// user chose not to save them.
    memory_secrets: HashMap<String, String>,
    /// Passwords read from the system keychain this run (`None`: none saved).
    /// Each keychain read can show a macOS permission prompt, and a
    /// connection opens several sessions, so it's read once and kept here.
    keychain_cache: std::cell::RefCell<HashMap<String, Option<String>>>,
    /// The latest error saving something to disk, until the app shows it.
    error: std::cell::RefCell<Option<String>>,
}

impl Store {
    pub fn open() -> Self {
        let (config_dir, data_dir) = match std::env::var_os("DATABUG_HOME") {
            Some(h) => {
                let h = PathBuf::from(h);
                (h.join("config"), h.join("data"))
            }
            None => match directories::ProjectDirs::from("dev", "DataBug", "DataBug") {
                Some(d) => (d.config_dir().to_path_buf(), d.data_dir().to_path_buf()),
                None => (PathBuf::from(".databug/config"), PathBuf::from(".databug/data")),
            },
        };
        // engine libraries downloaded on demand (DuckDB)
        databug_drivers::set_runtime_dir(data_dir.join("runtimes"));
        // SSH host keys DataBug trusted on first use (known_hosts format)
        databug_drivers::set_known_hosts_file(config_dir.join("known_hosts"));
        let store = Store { config_dir: config_dir.clone(), data_dir: data_dir.clone(), memory_secrets: HashMap::new(), keychain_cache: Default::default(), error: Default::default() };
        for dir in [&config_dir, &data_dir.join("catalogs")] {
            if let Err(e) = std::fs::create_dir_all(dir) {
                store.report(&format!("Couldn't create {}", dir.display()), &e);
            }
        }
        store
    }

    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    fn read_json<T: for<'de> Deserialize<'de>>(&self, path: PathBuf) -> Option<T> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Remember a failed save so the app can tell the user.
    fn report(&self, what: &str, e: &dyn std::fmt::Display) {
        *self.error.borrow_mut() = Some(format!("{what}: {e}"));
    }

    /// The latest save error, if any (cleared once taken).
    pub fn take_error(&self) -> Option<String> {
        self.error.borrow_mut().take()
    }

    /// Write JSON atomically: to a temporary file, then rename over the old one.
    fn write_json<T: Serialize>(&self, path: PathBuf, value: &T) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let text = match serde_json::to_string_pretty(value) {
            Ok(t) => t,
            Err(e) => return self.report(&format!("Couldn't save {name}"), &e),
        };
        let tmp = path.with_extension("tmp");
        if let Err(e) = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &path)) {
            let _ = std::fs::remove_file(&tmp);
            self.report(&format!("Couldn't save {name} (your change is only in memory)"), &e);
        }
    }

    pub fn load_connections(&self) -> Vec<ConnectionConfig> {
        self.read_json(self.config_dir.join("connections.json")).unwrap_or_default()
    }

    pub fn save_connections(&self, conns: &[ConnectionConfig]) {
        self.write_json(self.config_dir.join("connections.json"), &conns);
    }

    pub fn load_projects(&self) -> Vec<Project> {
        self.read_json(self.config_dir.join("projects.json")).unwrap_or_default()
    }

    pub fn save_projects(&self, projects: &[Project]) {
        self.write_json(self.config_dir.join("projects.json"), &projects);
    }

    pub fn load_settings(&self) -> Settings {
        self.read_json(self.config_dir.join("settings.json")).unwrap_or_default()
    }

    pub fn save_settings(&self, s: &Settings) {
        self.write_json(self.config_dir.join("settings.json"), s);
    }

    pub fn load_catalog(&self, id: &str) -> Option<Catalog> {
        self.read_json(self.data_dir.join("catalogs").join(format!("{id}.json")))
    }

    pub fn save_catalog(&self, id: &str, cat: &Catalog) {
        let path = self.data_dir.join("catalogs").join(format!("{id}.json"));
        match serde_json::to_string(cat) {
            Ok(text) => {
                if let Err(e) = std::fs::write(&path, text) {
                    self.report("Couldn't save the schema cache", &e);
                }
            }
            Err(e) => self.report("Couldn't save the schema cache", &e),
        }
    }

    pub fn delete_catalog(&self, id: &str) {
        match std::fs::remove_file(self.data_dir.join("catalogs").join(format!("{id}.json"))) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => self.report("Couldn't delete the schema cache", &e),
        }
    }

    pub fn load_editors(&self) -> Vec<SavedEditor> {
        let mut v: Vec<SavedEditor> = self.read_json(self.data_dir.join("editors.json")).unwrap_or_default();
        for e in &mut v {
            if let Some(t) = renamed_console(&e.title) {
                e.title = t;
            }
        }
        v
    }

    pub fn save_editors(&self, editors: &[SavedEditor]) {
        self.write_json(self.data_dir.join("editors.json"), &editors);
    }

    pub fn load_history(&self, max: usize) -> Vec<HistoryEntry> {
        let Ok(f) = std::fs::File::open(self.data_dir.join("history.jsonl")) else { return vec![] };
        let mut v: Vec<HistoryEntry> = std::io::BufReader::new(f).lines().map_while(Result::ok).filter_map(|l| serde_json::from_str(&l).ok()).collect();
        if v.len() > max {
            v.drain(..v.len() - max);
        }
        v
    }

    /// Add a statement to the history file, with passwords masked, and rotate
    /// the file if it exceeds `MAX_HISTORY_BYTES`.
    pub fn append_history(&self, e: &HistoryEntry) {
        self.append_history_with_cap(e, MAX_HISTORY_BYTES);
    }

    fn append_history_with_cap(&self, e: &HistoryEntry, max_bytes: u64) {
        let path = self.data_dir.join("history.jsonl");
        let e = HistoryEntry { sql: redact_secrets(&e.sql), ..e.clone() };
        let res = serde_json::to_string(&e).map_err(std::io::Error::other).and_then(|line| {
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
            writeln!(f, "{line}")?;
            drop(f);
            if max_bytes > 0 && std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > max_bytes {
                compact_jsonl(&path, max_bytes / 2)?;
            }
            Ok(())
        });
        if let Err(err) = res {
            self.report("Couldn't save query history", &err);
        }
    }

    // ---- secrets ----

    pub fn password(&self, id: &str) -> Option<String> {
        if let Some(p) = self.memory_secrets.get(id) {
            return Some(p.clone());
        }
        if std::env::var_os("DATABUG_NO_KEYRING").is_some() {
            return None;
        }
        if let Some(cached) = self.keychain_cache.borrow().get(id) {
            return cached.clone();
        }
        let found = keyring::Entry::new("databug", id).ok().and_then(|e| e.get_password().ok());
        self.keychain_cache.borrow_mut().insert(id.to_string(), found.clone());
        // macOS: an entry saved by an older DataBug belongs to that build's
        // signature, so reading it asks for the login password. Save it again,
        // once, so it belongs to this signed DataBug (the same identity in
        // every release) and later reads, after updates too, don't ask.
        if cfg!(target_os = "macos") {
            if let Some(pw) = &found {
                if self.keychain_owned_add(id) {
                    keychain_write(id, pw);
                }
            }
        }
        found
    }

    /// Store a password in the system keychain (in memory too, for this
    /// run). Returns false when it could only be kept in memory.
    pub fn set_password(&mut self, id: &str, password: &str, persist: bool) -> bool {
        self.memory_secrets.insert(id.to_string(), password.to_string());
        self.keychain_cache.borrow_mut().remove(id);
        if !persist || std::env::var_os("DATABUG_NO_KEYRING").is_some() {
            return !persist;
        }
        let ok = keychain_write(id, password);
        if ok {
            self.keychain_owned_add(id);
        }
        ok
    }

    /// Record that this DataBug wrote the keychain entry `id` (see
    /// `password`). Returns true when it wasn't recorded yet.
    fn keychain_owned_add(&self, id: &str) -> bool {
        let path = self.config_dir.join("keychain-owned");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if text.lines().any(|l| l == id) {
            return false;
        }
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| writeln!(f, "{id}"));
        true
    }

    pub fn forget_password(&mut self, id: &str) {
        // a later save writes a new entry, owned by this DataBug
        let path = self.config_dir.join("keychain-owned");
        if let Ok(text) = std::fs::read_to_string(&path) {
            let kept: Vec<&str> = text.lines().filter(|l| *l != id).collect();
            let _ = std::fs::write(&path, kept.iter().map(|l| format!("{l}\n")).collect::<String>());
        }
        self.memory_secrets.remove(id);
        self.keychain_cache.borrow_mut().remove(id);
        if std::env::var_os("DATABUG_NO_KEYRING").is_none() {
            if let Ok(e) = keyring::Entry::new("databug", id) {
                let _ = e.delete_credential();
            }
        }
    }
}

/// Write a password to the system keychain as a new entry. On macOS the
/// old entry is deleted first: updating an entry in place keeps the list of
/// apps allowed to read it, which may name an earlier DataBug build, and then
/// every read asks for the login password. A new entry belongs to this app.
fn keychain_write(id: &str, password: &str) -> bool {
    let Ok(e) = keyring::Entry::new("databug", id) else { return false };
    if cfg!(target_os = "macos") {
        let _ = e.delete_credential();
    }
    e.set_password(password).is_ok()
}

fn yes() -> bool {
    true
}

fn literal_quotes_default() -> bool {
    cfg!(target_os = "linux")
}

fn one() -> f32 {
    1.0
}

/// Maximum on-disk size of `history.jsonl` before older entries are compacted.
const MAX_HISTORY_BYTES: u64 = 2 * 1024 * 1024;

/// Keep the newest complete lines in `path` whose total byte length is at most
/// `target_bytes` (always keeping at least the most recent line), writing
/// atomically via a sibling `.tmp` file.
fn compact_jsonl(path: &std::path::Path, target_bytes: u64) -> std::io::Result<()> {
    let raw = std::fs::read(path)?;
    let content = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = content.lines().filter(|l| !l.is_empty()).collect();
    let mut kept_rev: Vec<&str> = Vec::new();
    let mut total: u64 = 0;
    for &line in lines.iter().rev() {
        let line_bytes = line.len() as u64 + 1;
        if !kept_rev.is_empty() && total + line_bytes > target_bytes {
            break;
        }
        kept_rev.push(line);
        total += line_bytes;
    }
    kept_rev.reverse();
    let mut out = String::with_capacity(total as usize);
    for line in kept_rev {
        out.push_str(line);
        out.push('\n');
    }
    let tmp = path.with_extension("jsonl.tmp");
    if let Err(e) = std::fs::write(&tmp, out).and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Mask passwords and secrets inside SQL/commands before it's written to disk:
/// `PASSWORD 'x'`, `PASSWORD = 'x'`, `IDENTIFIED BY x`, `SECRET = 'x'`,
/// MongoDB's `pwd: "x"`, Redis `AUTH <pass>` / `AUTH <user> <pass>`, and
/// URI credentials `scheme://user:pass@host`.
pub fn redact_secrets(sql: &str) -> String {
    use std::sync::OnceLock;
    static PATTERNS: OnceLock<Vec<regex::Regex>> = OnceLock::new();
    static REDIS_AUTH: OnceLock<regex::Regex> = OnceLock::new();
    static URI_CREDS: OnceLock<regex::Regex> = OnceLock::new();
    let pats = PATTERNS.get_or_init(|| {
        let quoted = r#"'(?:[^']|'')*'|"(?:[^"]|"")*"|N'(?:[^']|'')*'"#;
        [
            format!(r"(?i)(\b(?:PASSWORD|SECRET)\s*(?:=|\s)\s*)(?:{quoted})"),
            format!(r"(?i)(\bIDENTIFIED\s+(?:WITH\s+\S+\s+)?BY\s+(?:PASSWORD\s+)?)(?:{quoted}|[^\s;]+)"),
            format!(r#"(?i)(\bpwd\s*:\s*)(?:{quoted})"#),
        ]
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .collect()
    });
    let redis_auth = REDIS_AUTH.get_or_init(|| {
        regex::Regex::new(
            r#"(?im)^([ \t]*AUTH[ \t]+)(?P<a1>"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|[^\s#;]+)(?:([ \t]+)(?P<a2>"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|[^\s#;]+))?"#,
        )
        .expect("valid redis auth regex")
    });
    let uri_creds = URI_CREDS.get_or_init(|| {
        regex::Regex::new(r#"(?i)([a-z][a-z0-9+.-]*://)([^\s"'<>?#]+)"#)
            .expect("valid uri creds regex")
    });
    let mut out = sql.to_string();
    for re in pats {
        out = re.replace_all(&out, "${1}'***'").into_owned();
    }
    out = redis_auth
        .replace_all(&out, |caps: &regex::Captures<'_>| {
            if caps.name("a2").is_some() {
                format!("{}{}{}'***'", &caps[1], &caps["a1"], &caps[3])
            } else {
                format!("{}'***'", &caps[1])
            }
        })
        .into_owned();
    out = uri_creds
        .replace_all(&out, |caps: &regex::Captures<'_>| {
            let scheme = &caps[1];
            let rest = &caps[2];
            redact_uri_authority(scheme, rest).unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned();
    out
}

fn redact_uri_authority(scheme: &str, rest: &str) -> Option<String> {
    let colon = rest.find(':')?;
    if colon == 0 || rest[..colon].contains('/') || rest[..colon].contains('@') {
        return None;
    }
    let user = &rest[..colon];
    let after_colon = &rest[colon + 1..];
    let first_slash = after_colon.find('/');
    let before_slash = match first_slash {
        Some(i) => &after_colon[..i],
        None => after_colon,
    };
    let at = if let Some(at) = before_slash.rfind('@') {
        at
    } else if !before_slash.is_empty() && before_slash.bytes().all(|b| b.is_ascii_digit()) {
        // host:port/path containing an '@' (e.g. email in path), not userinfo
        return None;
    } else {
        after_colon.rfind('@')?
    };
    if at == 0 || at + 1 >= after_colon.len() {
        return None;
    }
    Some(format!("{scheme}{user}:***{}", &after_colon[at..]))
}

/// Consoles were named "console", "console_2", …; they're query consoles now.
/// A title someone chose themselves stays as it is.
fn renamed_console(title: &str) -> Option<String> {
    if title == "console" {
        return Some("query console".into());
    }
    let n = title.strip_prefix("console_")?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| format!("query console {n}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_are_masked_in_history() {
        assert_eq!(redact_secrets("ALTER USER app WITH PASSWORD 'hunter2';"), "ALTER USER app WITH PASSWORD '***';");
        assert_eq!(redact_secrets("CREATE LOGIN app WITH PASSWORD = N'p''w', CHECK_POLICY = OFF"), "CREATE LOGIN app WITH PASSWORD = '***', CHECK_POLICY = OFF");
        assert_eq!(redact_secrets("create user 'a'@'%' identified by 'pw1'"), "create user 'a'@'%' identified by '***'");
        assert_eq!(redact_secrets("ALTER USER a IDENTIFIED WITH caching_sha2_password BY 'x'"), "ALTER USER a IDENTIFIED WITH caching_sha2_password BY '***'");
        assert_eq!(redact_secrets("CREATE USER scott IDENTIFIED BY tiger"), "CREATE USER scott IDENTIFIED BY '***'");
        assert_eq!(redact_secrets("CREATE CREDENTIAL c WITH IDENTITY = 'u', SECRET = 'abc'"), "CREATE CREDENTIAL c WITH IDENTITY = 'u', SECRET = '***'");
        assert_eq!(redact_secrets(r#"db.createUser({user: "a", pwd: "s3cret", roles: []})"#), r#"db.createUser({user: "a", pwd: '***', roles: []})"#);
        // ordinary SQL is untouched
        let q = "SELECT password_hash FROM users WHERE name = 'password'";
        assert_eq!(redact_secrets(q), q);
        // Redis AUTH (1-arg and 2-arg, quoted and unquoted)
        assert_eq!(redact_secrets("AUTH s3cret"), "AUTH '***'");
        assert_eq!(redact_secrets("auth \"my secret\""), "auth '***'");
        assert_eq!(redact_secrets("AUTH default s3cret"), "AUTH default '***'");
        assert_eq!(redact_secrets("  AUTH alice \"p@ss word\"\nGET key"), "  AUTH alice '***'\nGET key");
        // URI credentials (including passwords with '/' or '@')
        assert_eq!(
            redact_secrets("COPY t FROM 'postgres://admin:topsecret@db.example.com:5432/app'"),
            "COPY t FROM 'postgres://admin:***@db.example.com:5432/app'"
        );
        assert_eq!(
            redact_secrets("SELECT 'redis://user:p4ss@192.0.2.10:6379/0', 'https://example.com/a'"),
            "SELECT 'redis://user:***@192.0.2.10:6379/0', 'https://example.com/a'"
        );
        assert_eq!(
            redact_secrets("postgres://admin:pa/ss@db/app"),
            "postgres://admin:***@db/app"
        );
        assert_eq!(
            redact_secrets("postgres://admin:p@ss@db/app"),
            "postgres://admin:***@db/app"
        );
        // URL port + '@' in path/query must not be treated as userinfo credentials
        assert_eq!(
            redact_secrets("http://example.com:8080/users/alice@example.com"),
            "http://example.com:8080/users/alice@example.com"
        );
        assert_eq!(
            redact_secrets("https://example.com:443?email=alice@example.com"),
            "https://example.com:443?email=alice@example.com"
        );
    }

    #[test]
    fn save_editors_preserves_text_while_history_redacts_secrets() {
        let dir = std::env::temp_dir().join(format!("databug-store-redact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Store { config_dir: dir.join("config"), data_dir: dir.join("data"), memory_secrets: HashMap::new(), keychain_cache: Default::default(), error: Default::default() };
        let sql = "AUTH default s3cret\nSELECT 'postgres://u:pw@host/db'";
        let editors = vec![SavedEditor {
            id: 1,
            conn_id: "c1".into(),
            title: "query console".into(),
            text: sql.into(),
            schema: None,
            file_path: None,
            updated: 1,
        }];
        store.save_editors(&editors);
        let loaded = store.load_editors();
        assert_eq!(loaded[0].text, sql);
        store.append_history(&HistoryEntry {
            at: 1,
            connection: "c1".into(),
            sql: sql.into(),
            ms: 1,
            ok: true,
        });
        let raw_hist = std::fs::read_to_string(dir.join("data/history.jsonl")).unwrap();
        assert!(!raw_hist.contains("s3cret"), "{raw_hist}");
        assert!(!raw_hist.contains(":pw@"), "{raw_hist}");
        assert!(raw_hist.contains("AUTH default '***'"), "{raw_hist}");
        assert!(raw_hist.contains("postgres://u:***@host/db"), "{raw_hist}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_jsonl_is_capped_and_keeps_newest_entries() {
        let dir = std::env::temp_dir().join(format!("databug-store-hist-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Store { config_dir: dir.join("config"), data_dir: dir.join("data"), memory_secrets: HashMap::new(), keychain_cache: Default::default(), error: Default::default() };
        let cap = 600u64;
        for i in 0..40u64 {
            store.append_history_with_cap(
                &HistoryEntry { at: i, connection: "local".into(), sql: format!("SELECT {i} AS num, 'payload-{i:04}'"), ms: 1, ok: true },
                cap,
            );
        }
        let path = dir.join("data/history.jsonl");
        let len = std::fs::metadata(&path).unwrap().len();
        assert!(len <= cap, "history.jsonl size {len} exceeded cap {cap}");
        let loaded = store.load_history(100);
        assert!(!loaded.is_empty());
        assert!(loaded.len() < 40, "older entries should have been rotated out");
        assert_eq!(loaded.last().unwrap().at, 39, "newest entry must be preserved");
        for w in loaded.windows(2) {
            assert!(w[0].at < w[1].at, "entries must remain in chronological order");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_saves_are_reported() {
        let dir = std::env::temp_dir().join(format!("databug-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // a file where the config directory should be makes every save fail
        let blocker = dir.join("config");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let store = Store { config_dir: blocker, data_dir: dir.join("data"), memory_secrets: HashMap::new(), keychain_cache: Default::default(), error: Default::default() };
        store.save_settings(&Settings::default());
        let err = store.take_error().expect("the failed save is reported");
        assert!(err.contains("settings.json"), "{err}");
        assert!(store.take_error().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_console_names_become_query_consoles() {
        assert_eq!(super::renamed_console("console").as_deref(), Some("query console"));
        assert_eq!(super::renamed_console("console_3").as_deref(), Some("query console 3"));
        assert_eq!(super::renamed_console("Drop orders"), None);
        assert_eq!(super::renamed_console("console_x"), None);
    }
}
