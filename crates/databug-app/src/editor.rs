//! The SQL editor: syntax highlighting, line numbers, current-line and
//! running-statement highlights, inspections, and the completion popup.

use crate::theme::Palette;
use eframe::egui::{self, text::CCursor, text::CCursorRange, Color32, CornerRadius, FontId, Galley, Key, Margin, Modifiers, Pos2, Rect, RichText, Sense, Stroke, TextFormat};
use std::ops::Range;
use std::sync::Arc;
use databug_core::{Catalog, Dialect};
use databug_sql::{inspect, tokenize, CompletionItem, Diagnostic, ItemKind, Severity, TokKind};

const MAX_UNDO_ENTRIES: usize = 200;
const MAX_UNDO_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
struct UndoEntry {
    text: String,
    cursor: usize,
    selection: Option<Range<usize>>,
}

fn trim_undo_stack(stack: &mut Vec<UndoEntry>, max_bytes: usize) {
    while stack.len() > MAX_UNDO_ENTRIES {
        stack.remove(0);
    }
    let mut total: usize = stack.iter().map(|e| e.text.len()).sum();
    while stack.len() > 1 && total > max_bytes {
        total = total.saturating_sub(stack.remove(0).text.len());
    }
}

struct Popup {
    items: Vec<CompletionItem>,
    replace: Range<usize>,
    selected: usize,
    scroll_to_selected: bool,
    /// Where the list was drawn last frame: pressing on it takes the focus
    /// from the text, and that mustn't close it before the click lands.
    rect: Option<Rect>,
}

/// The find / replace bar (Ctrl/⌘ + F, Ctrl + H), modelled on VS Code:
/// match case, whole word and regex toggles, "3 of 12", Enter / Shift+Enter
/// to step, Esc to close.
#[derive(Default)]
pub struct Find {
    pub open: bool,
    pub query: String,
    pub replace: String,
    pub show_replace: bool,
    pub case: bool,
    pub word: bool,
    pub regex: bool,
    /// index into `matches` of the highlighted match
    current: Option<usize>,
    matches: Vec<Range<usize>>,
    error: Option<String>,
    key: Option<(u64, String, bool, bool, bool)>,
    focus_query: bool,
    scroll_to: Option<Range<usize>>,
}

impl Find {
    pub fn query_id(editor: egui::Id) -> egui::Id {
        editor.with("find-query")
    }

    fn regex(&self) -> Result<Option<regex::Regex>, String> {
        if self.query.is_empty() {
            return Ok(None);
        }
        let pat = if self.regex { self.query.clone() } else { regex::escape(&self.query) };
        let pat = if self.word { format!(r"\b(?:{pat})\b") } else { pat };
        regex::RegexBuilder::new(&pat).case_insensitive(!self.case).multi_line(true).build().map(Some).map_err(|e| {
            let msg = e.to_string();
            msg.lines().last().unwrap_or("invalid pattern").trim().to_string()
        })
    }

    fn refresh(&mut self, text: &str, version: u64) {
        let key = (version, self.query.clone(), self.case, self.word, self.regex);
        if self.key.as_ref() == Some(&key) {
            return;
        }
        self.key = Some(key);
        self.matches.clear();
        self.error = None;
        match self.regex() {
            Ok(Some(re)) => {
                for m in re.find_iter(text) {
                    if m.start() == m.end() {
                        continue;
                    }
                    self.matches.push(m.range());
                    if self.matches.len() >= 20_000 {
                        break;
                    }
                }
            }
            Ok(None) => {}
            Err(e) => self.error = Some(e),
        }
        if let Some(c) = self.current {
            if c >= self.matches.len() {
                self.current = None;
            }
        }
    }
}

pub struct Editor {
    pub text: String,
    pub id: egui::Id,
    /// Cursor and selection as byte offsets, updated every frame.
    pub cursor: usize,
    pub selection: Option<Range<usize>>,
    pub running: Option<Range<usize>>,
    pub error: Option<Range<usize>>,
    pub dialect: Dialect,
    popup: Option<Popup>,
    diagnostics: Vec<Diagnostic>,
    diag_key: (u64, u64),
    /// Where the cursor was right after the last change of text: while it
    /// stays there, the word being typed isn't marked as unknown yet.
    typing_at: Option<usize>,
    version: u64,
    job_cache: Option<(u64, f32, egui::text::LayoutJob)>,
    last_galley: Option<(Arc<Galley>, Pos2)>,
    pending_cursor: Option<(usize, Option<usize>)>,
    wants_focus: bool,
    pub find: Find,
    /// Set when the user asks to search the whole database for the find text.
    pub search_database: Option<String>,
    /// Byte offset of a name whose definition the user asked to open
    /// (Ctrl/⌘ + B, Ctrl/⌘ + click, Control + F on macOS).
    pub goto: Option<usize>,
    /// Schema unqualified names resolve to in this console; `None` is the
    /// connection's default.
    schema: Option<String>,
    /// The catalog with `schema` as its default, rebuilt when either changes.
    scoped: Option<(u64, String, Arc<Catalog>)>,
    /// Something the app does for the editor's right-click menu.
    pub request: Option<EditorRequest>,
    /// *Paste* was chosen in the right-click menu: insert the clipboard text
    /// when the window delivers it.
    pending_paste: bool,
    /// Where the right-click menu was opened (byte offset), for *Go to definition*.
    menu_at: Option<usize>,
    /// Open the completion list on the next frame, as Ctrl + Space does
    /// (screenshot scenes).
    pub complete_now: bool,
    /// Character where the primary button went down, while it's held, so a
    /// drag too short for egui to count (under one letter) still selects.
    press_anchor: Option<usize>,
    /// Other uses of the name at the cursor (soft-highlighted), and the
    /// (text version, cursor) they were found for.
    usages: Vec<Range<usize>>,
    usages_key: (u64, usize),
    /// Type `'` and `"` directly even when the layout makes those keys dead
    /// (US-International, for example). The next key then uses its plain
    /// character, so `'select'` stays ASCII.
    literal_quotes: bool,
    /// A quote key is down and hasn't produced text yet: on a dead-key layout
    /// its release is what tells us it was a quote.
    quote_down: Option<(Modifiers, bool)>,
    /// A quote was inserted when a dead quote key was released; the next key
    /// must use its plain character instead of the composed accent.
    pending_quote: bool,
    undo_stack: Vec<UndoEntry>,
    redo_stack: Vec<UndoEntry>,
    last_typing_undo: Option<std::time::Instant>,
}

/// Right-click menu items the app carries out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EditorRequest {
    Run,
    RunScript,
    Format,
}

/// What was picked in the editor's right-click menu.
#[derive(Clone, Copy)]
enum MenuPick {
    Cut,
    Copy,
    Paste,
    SelectAll,
    Run,
    RunScript,
    GoTo,
    Find,
    Format,
    Comment,
}

fn char_to_byte(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(s.len())
}

fn byte_to_char(s: &str, b: usize) -> usize {
    s[..b.min(s.len())].chars().count()
}

fn pos_of(g: &Galley, ci: usize) -> Rect {
    g.pos_from_cursor(&g.from_ccursor(CCursor::new(ci)))
}

/// The character a key would type on a plain US layout. Used right after a
/// dead quote key, where the composed text would otherwise turn `'s` into
/// `ś`: the quote is already literal, so the next key has to be literal too.
fn plain_key(key: Key, modifiers: Modifiers) -> Option<char> {
    let shift = modifiers.shift;
    let lower = |c: char| if shift { c.to_ascii_uppercase() } else { c };
    Some(match key {
        Key::A => lower('a'),
        Key::B => lower('b'),
        Key::C => lower('c'),
        Key::D => lower('d'),
        Key::E => lower('e'),
        Key::F => lower('f'),
        Key::G => lower('g'),
        Key::H => lower('h'),
        Key::I => lower('i'),
        Key::J => lower('j'),
        Key::K => lower('k'),
        Key::L => lower('l'),
        Key::M => lower('m'),
        Key::N => lower('n'),
        Key::O => lower('o'),
        Key::P => lower('p'),
        Key::Q => lower('q'),
        Key::R => lower('r'),
        Key::S => lower('s'),
        Key::T => lower('t'),
        Key::U => lower('u'),
        Key::V => lower('v'),
        Key::W => lower('w'),
        Key::X => lower('x'),
        Key::Y => lower('y'),
        Key::Z => lower('z'),
        Key::Num0 => if shift { ')' } else { '0' },
        Key::Num1 => if shift { '!' } else { '1' },
        Key::Num2 => if shift { '@' } else { '2' },
        Key::Num3 => if shift { '#' } else { '3' },
        Key::Num4 => if shift { '$' } else { '4' },
        Key::Num5 => if shift { '%' } else { '5' },
        Key::Num6 => if shift { '^' } else { '6' },
        Key::Num7 => if shift { '&' } else { '7' },
        Key::Num8 => if shift { '*' } else { '8' },
        Key::Num9 => if shift { '(' } else { '9' },
        Key::Space => ' ',
        Key::Minus => if shift { '_' } else { '-' },
        Key::Equals => if shift { '+' } else { '=' },
        Key::OpenBracket => if shift { '{' } else { '[' },
        Key::CloseBracket => if shift { '}' } else { ']' },
        Key::Backslash => if shift { '|' } else { '\\' },
        Key::Semicolon => if shift { ':' } else { ';' },
        Key::Quote => if shift { '"' } else { '\'' },
        Key::Comma => if shift { '<' } else { ',' },
        Key::Period => if shift { '>' } else { '.' },
        Key::Slash => if shift { '?' } else { '/' },
        Key::Backtick => if shift { '~' } else { '`' },
        Key::Plus => '+',
        Key::Pipe => '|',
        Key::Colon => ':',
        Key::Questionmark => '?',
        Key::Exclamationmark => '!',
        Key::OpenCurlyBracket => '{',
        Key::CloseCurlyBracket => '}',
        _ => return None,
    })
}

impl Editor {
    pub fn new(id: egui::Id, text: String, dialect: Dialect) -> Self {
        Editor {
            text,
            id,
            cursor: 0,
            selection: None,
            running: None,
            error: None,
            dialect,
            popup: None,
            diagnostics: Vec::new(),
            diag_key: (u64::MAX, u64::MAX),
            typing_at: None,
            version: 1,
            job_cache: None,
            last_galley: None,
            pending_cursor: None,
            wants_focus: true,
            find: Find::default(),
            search_database: None,
            goto: None,
            schema: None,
            scoped: None,
            request: None,
            pending_paste: false,
            menu_at: None,
            complete_now: false,
            press_anchor: None,
            usages: Vec::new(),
            usages_key: (u64::MAX, usize::MAX),
            literal_quotes: false,
            quote_down: None,
            pending_quote: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_typing_undo: None,
        }
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(UndoEntry {
            text: self.text.clone(),
            cursor: self.cursor,
            selection: self.selection.clone(),
        });
        trim_undo_stack(&mut self.undo_stack, MAX_UNDO_BYTES);
        self.redo_stack.clear();
        self.last_typing_undo = None;
    }

    pub fn clear_undo(&mut self) {
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.last_typing_undo = None;
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack.push(UndoEntry {
            text: self.text.clone(),
            cursor: self.cursor,
            selection: self.selection.clone(),
        });
        trim_undo_stack(&mut self.redo_stack, MAX_UNDO_BYTES);
        self.restore_snapshot(prev);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push(UndoEntry {
            text: self.text.clone(),
            cursor: self.cursor,
            selection: self.selection.clone(),
        });
        trim_undo_stack(&mut self.undo_stack, MAX_UNDO_BYTES);
        self.restore_snapshot(next);
        true
    }

    fn restore_snapshot(&mut self, snap: UndoEntry) {
        self.text = snap.text;
        let len = self.text.len();
        self.cursor = snap.cursor.min(len);
        self.selection = snap.selection.map(|r| r.start.min(len)..r.end.min(len));
        let anchor = self.selection.as_ref().map(|r| if self.cursor == r.start { r.end } else { r.start });
        self.pending_cursor = Some((self.cursor, anchor));
        self.version += 1;
        self.job_cache = None;
        self.popup = None;
        self.error = None;
        self.last_typing_undo = None;
    }

    /// Settings → *Type quotes directly*: `'` and `"` are inserted even when
    /// the keyboard layout turns them into dead keys.
    pub fn set_literal_quotes(&mut self, on: bool) {
        if self.literal_quotes != on {
            self.literal_quotes = on;
            self.quote_down = None;
            self.pending_quote = false;
        }
    }

    pub fn schema(&self) -> Option<&str> {
        self.schema.as_deref()
    }

    /// Resolve unqualified names in `schema` (completion, inspections).
    pub fn set_schema(&mut self, schema: Option<String>) {
        if self.schema != schema {
            self.schema = schema;
            self.scoped = None;
            self.diag_key = (u64::MAX, u64::MAX);
            self.job_cache = None;
        }
    }

    /// Increases whenever the text changes.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// `catalog` as seen from this console's schema.
    fn scoped_catalog(&mut self, catalog: Option<&Catalog>, catalog_gen: u64) -> Option<Arc<Catalog>> {
        let (cat, schema) = (catalog?, self.schema.as_deref()?);
        if cat.default_schema.eq_ignore_ascii_case(schema) || cat.schema(schema).is_none() {
            return None;
        }
        if let Some((g, s, c)) = &self.scoped {
            if *g == catalog_gen && s == schema {
                return Some(c.clone());
            }
        }
        let mut c = cat.clone();
        c.default_schema = cat.schema(schema).map(|s| s.name.clone()).unwrap_or_default();
        let c = Arc::new(c);
        self.scoped = Some((catalog_gen, schema.to_string(), c.clone()));
        Some(c)
    }

    /// Open the find bar (or the find + replace bar), seeded with the
    /// selection when it's on one line, and focus the search field.
    pub fn open_find(&mut self, replace: bool) {
        if let Some(sel) = self.selected_text() {
            if !sel.contains('\n') && sel.len() < 200 {
                self.find.query = sel.to_string();
            }
        }
        self.find.open = true;
        self.find.show_replace |= replace;
        self.find.focus_query = true;
        self.find.key = None;
    }

    pub fn close_find(&mut self) {
        self.find.open = false;
        self.find.current = None;
        self.wants_focus = true;
    }

    pub fn find_focused(&self, ctx: &egui::Context) -> bool {
        let q = Find::query_id(self.id);
        ctx.memory(|m| m.focused() == Some(q) || m.focused() == Some(self.id.with("find-replace")))
    }

    /// Step to the next (or previous) match after the cursor.
    pub fn find_step(&mut self, forward: bool) {
        self.find.refresh(&self.text, self.version);
        let n = self.find.matches.len();
        if n == 0 {
            return;
        }
        let i = match self.find.current {
            Some(c) => {
                if forward {
                    (c + 1) % n
                } else {
                    (c + n - 1) % n
                }
            }
            None => {
                let at = self.selection.as_ref().map(|r| r.start).unwrap_or(self.cursor);
                if forward {
                    self.find.matches.iter().position(|m| m.start >= at).unwrap_or(0)
                } else {
                    self.find.matches.iter().rposition(|m| m.start < at).unwrap_or(n - 1)
                }
            }
        };
        self.go_to_match(i);
    }

    fn go_to_match(&mut self, i: usize) {
        let Some(m) = self.find.matches.get(i).cloned() else { return };
        self.find.current = Some(i);
        self.find.scroll_to = Some(m.clone());
        // select the match without taking focus from the find field
        self.pending_cursor = Some((m.end, Some(m.start)));
        self.selection = Some(m.clone());
        self.cursor = m.end;
    }

    fn replacement_for(&self, re: &regex::Regex, matched: &str) -> String {
        if self.find.regex {
            re.replace(matched, self.find.replace.as_str()).into_owned()
        } else {
            self.find.replace.clone()
        }
    }

    pub fn replace_current(&mut self) {
        self.find.refresh(&self.text, self.version);
        let Ok(Some(re)) = self.find.regex() else { return };
        let Some(i) = self.find.current.filter(|i| *i < self.find.matches.len()) else {
            self.find_step(true);
            return;
        };
        let m = self.find.matches[i].clone();
        let new = self.replacement_for(&re, &self.text[m.clone()]);
        if new != self.text[m.clone()] {
            self.push_undo();
        }
        self.text.replace_range(m.clone(), &new);
        self.version += 1;
        self.job_cache = None;
        self.find.refresh(&self.text, self.version);
        // continue with the first match after the replaced text
        let after = m.start + new.len();
        let next = self.find.matches.iter().position(|r| r.start >= after).or(if self.find.matches.is_empty() { None } else { Some(0) });
        self.find.current = None;
        match next {
            Some(n) => self.go_to_match(n),
            None => self.pending_cursor = Some((after, None)),
        }
    }

    pub fn replace_all(&mut self) -> usize {
        self.find.refresh(&self.text, self.version);
        let Ok(Some(re)) = self.find.regex() else { return 0 };
        let n = self.find.matches.len();
        if n == 0 {
            return 0;
        }
        let new = if self.find.regex { re.replace_all(&self.text, self.find.replace.as_str()).into_owned() } else { re.replace_all(&self.text, regex::NoExpand(&self.find.replace)).into_owned() };
        let cursor = self.cursor.min(new.len());
        if new != self.text {
            self.push_undo();
        }
        self.text = new;
        self.version += 1;
        self.job_cache = None;
        self.find.current = None;
        self.pending_cursor = Some((cursor, None));
        n
    }

    /// The find bar row. Returns true when the editor should take focus back.
    fn find_bar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let ctx = ui.ctx().clone();
        let qid = Find::query_id(self.id);
        let rid = self.id.with("find-replace");
        let focused = ctx.memory(|m| m.focused() == Some(qid) || m.focused() == Some(rid));
        let mut step: Option<bool> = None;
        let mut close = false;
        let mut replace_one = false;
        let mut replace_all = false;
        if focused {
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::SHIFT, Key::Enter) {
                    step = Some(false);
                } else if i.consume_key(Modifiers::NONE, Key::Enter) {
                    if ctx.memory(|m| m.focused() == Some(rid)) {
                        replace_one = true;
                    } else {
                        step = Some(true);
                    }
                }
                if i.consume_key(Modifiers::COMMAND | Modifiers::ALT, Key::Enter) {
                    replace_all = true;
                }
                if i.consume_key(Modifiers::NONE, Key::Escape) {
                    close = true;
                }
                if i.consume_key(Modifiers::ALT, Key::C) {
                    self.find.case = !self.find.case;
                }
                if i.consume_key(Modifiers::ALT, Key::W) {
                    self.find.word = !self.find.word;
                }
                if i.consume_key(Modifiers::ALT, Key::R) {
                    self.find.regex = !self.find.regex;
                }
            });
        }
        let toggle = |ui: &mut egui::Ui, on: &mut bool, label: &str, tip: &str| {
            let rt = RichText::new(label).font(FontId::monospace(11.5)).color(if *on { p.text } else { p.muted });
            let b = egui::Button::new(rt).fill(if *on { p.selection } else { Color32::TRANSPARENT }).stroke(if *on { Stroke::new(1.0_f32, p.accent) } else { Stroke::NONE }).min_size(egui::vec2(22.0, 20.0));
            if ui.add(b).on_hover_text(tip).clicked() {
                *on = !*on;
            }
        };
        egui::Frame::new().fill(p.raised).stroke(Stroke::new(1.0_f32, p.border)).corner_radius(CornerRadius::same(6)).inner_margin(Margin::symmetric(6, 4)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                let arrow = if self.find.show_replace { "▼" } else { "▶" };
                if ui.add(egui::Button::new(RichText::new(arrow).color(p.muted)).frame(false)).on_hover_text("Toggle replace  (Ctrl + H)").clicked() {
                    self.find.show_replace = !self.find.show_replace;
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        let te = egui::TextEdit::singleline(&mut self.find.query).id(qid).hint_text(RichText::new("Find").color(p.faint)).desired_width(220.0).font(FontId::monospace(12.0));
                        let r = crate::theme::text_field(ui, p, te, 220.0, crate::theme::FIELD_H_COMPACT);
                        if self.find.focus_query {
                            r.request_focus();
                            let mut st = egui::TextEdit::load_state(&ctx, qid).unwrap_or_default();
                            let n = self.find.query.chars().count();
                            st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(n))));
                            st.store(&ctx, qid);
                            self.find.focus_query = false;
                        }
                        if r.changed() {
                            self.find.current = None;
                            self.find.refresh(&self.text, self.version);
                            // jump as you type, like VS Code
                            if !self.find.matches.is_empty() {
                                let at = self.selection.as_ref().map(|r| r.start).unwrap_or(self.cursor);
                                let i = self.find.matches.iter().position(|m| m.end >= at).unwrap_or(0);
                                self.go_to_match(i);
                            }
                        }
                        toggle(ui, &mut self.find.case, "Aa", "Match case  (Alt + C)");
                        toggle(ui, &mut self.find.word, "ab", "Match whole word  (Alt + W)");
                        toggle(ui, &mut self.find.regex, ".*", "Use regular expression  (Alt + R)");
                        self.find.refresh(&self.text, self.version);
                        let n = self.find.matches.len();
                        let (status, color) = if let Some(e) = &self.find.error {
                            (e.chars().take(40).collect::<String>(), p.danger)
                        } else if self.find.query.is_empty() {
                            (String::new(), p.muted)
                        } else if n == 0 {
                            ("No results".to_string(), p.danger)
                        } else {
                            let cur = self.find.current.map(|c| (c + 1).to_string()).unwrap_or_else(|| "?".into());
                            (format!("{cur} of {n}{}", if n >= 20_000 { "+" } else { "" }), p.muted)
                        };
                        ui.add_sized([74.0, 20.0], egui::Label::new(RichText::new(status).size(11.5).color(color)));
                        if ui.add_enabled(n > 0, egui::Button::new("↑").frame(false)).on_hover_text("Previous match  (Shift + Enter)").clicked() {
                            step = Some(false);
                        }
                        if ui.add_enabled(n > 0, egui::Button::new("↓").frame(false)).on_hover_text("Next match  (Enter)").clicked() {
                            step = Some(true);
                        }
                        if ui.add_enabled(!self.find.query.is_empty(), egui::Button::new(RichText::new("Search DB").size(11.5).color(p.accent)).frame(false)).on_hover_text("Search the whole database for this text  (Ctrl/⌘ + F again)").clicked() {
                            self.search_database = Some(self.find.query.clone());
                        }
                        if ui.add(egui::Button::new(RichText::new("×").size(14.0).color(p.muted)).frame(false)).on_hover_text("Close  (Esc)").clicked() {
                            close = true;
                        }
                    });
                    if self.find.show_replace {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut self.find.replace).id(rid).hint_text(if self.find.regex { "Replace ($1 for groups)" } else { "Replace" }).font(FontId::monospace(12.0)), 220.0, crate::theme::FIELD_H_COMPACT);
                            let n = self.find.matches.len();
                            if ui.add_enabled(n > 0, egui::Button::new("Replace")).on_hover_text("Replace this match  (Enter in the replace field)").clicked() {
                                replace_one = true;
                            }
                            if ui.add_enabled(n > 0, egui::Button::new("All")).on_hover_text("Replace all  (Ctrl/⌘ + Alt + Enter)").clicked() {
                                replace_all = true;
                            }
                        });
                    }
                });
            });
        });
        if let Some(f) = step {
            self.find_step(f);
        }
        if replace_one {
            self.replace_current();
        }
        if replace_all {
            self.replace_all();
        }
        if close {
            self.close_find();
        }
    }

    pub fn focus(&mut self) {
        self.wants_focus = true;
    }

    /// Replace the whole text and put the cursor at the end.
    pub fn set_text(&mut self, text: String) {
        if self.text != text {
            self.push_undo();
        }
        self.text = text;
        self.version += 1;
        self.job_cache = None;
        let end = self.text.len();
        self.pending_cursor = Some((end, None));
        self.popup = None;
        self.error = None;
    }

    /// Insert text at the cursor (replacing the selection).
    pub fn insert(&mut self, s: &str) {
        let (a, b) = match &self.selection {
            Some(r) => (r.start, r.end),
            None => (self.cursor, self.cursor),
        };
        let a = a.min(self.text.len());
        let b = b.min(self.text.len()).max(a);
        if a != b || !s.is_empty() {
            self.push_undo();
        }
        self.text.replace_range(a..b, s);
        self.version += 1;
        self.job_cache = None;
        self.pending_cursor = Some((a + s.len(), None));
        self.wants_focus = true;
    }

    /// Replace a byte range now, as one undoable step (`select` only takes
    /// effect on the next frame).
    pub fn replace_range(&mut self, r: Range<usize>, s: &str) {
        self.selection = Some(r);
        self.insert(s);
    }

    /// Select a byte range (used to show which statement will run).
    pub fn select(&mut self, r: Range<usize>) {
        self.pending_cursor = Some((r.end, Some(r.start)));
    }

    pub fn selected_text(&self) -> Option<&str> {
        let r = self.selection.as_ref()?;
        let s = self.text.get(r.clone())?;
        (!s.trim().is_empty()).then_some(s)
    }

    pub fn line_col(&self) -> (usize, usize) {
        let before = &self.text[..self.cursor.min(self.text.len())];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().map(|l| l.chars().count()).unwrap_or(0) + 1;
        (line, col)
    }

    /// The inspections to show: all of them except an unknown name the
    /// cursor is still typing (until a space, `;` or a cursor move).
    pub fn diagnostics(&self) -> Vec<&Diagnostic> {
        let hidden = self.typing_diag();
        self.diagnostics.iter().enumerate().filter(|(i, _)| Some(*i) != hidden).map(|(_, d)| d).collect()
    }

    /// The error under the word being typed, if any (see `typing_at`).
    fn typing_diag(&self) -> Option<usize> {
        let at = self.typing_at.filter(|&at| at == self.cursor)?;
        self.diagnostics.iter().position(|d| d.severity == Severity::Error && d.range.start <= at && at <= d.range.end)
    }

    fn open_completion(&mut self, catalog: Option<&Catalog>, others: &[(String, &Catalog)], explicit: bool) {
        let c = databug_sql::complete_in(&self.text, self.cursor, catalog, others, self.dialect);
        if c.items.is_empty() || (!explicit && c.prefix.is_empty() && !self.text[..self.cursor].ends_with('.')) {
            self.popup = None;
            return;
        }
        self.popup = Some(Popup { items: c.items, replace: c.replace, selected: 0, scroll_to_selected: true, rect: None });
    }

    fn accept(&mut self, idx: usize) {
        let Some(p) = self.popup.take() else { return };
        let Some(item) = p.items.get(idx) else { return };
        let r = p.replace.start.min(self.text.len())..p.replace.end.min(self.text.len());
        if self.text[r.clone()] != item.insert {
            self.push_undo();
        }
        self.text.replace_range(r.clone(), &item.insert);
        self.version += 1;
        self.job_cache = None;
        self.pending_cursor = Some((r.start + item.insert.len(), None));
    }

    pub fn toggle_comment(&mut self) {
        let (a, b) = match &self.selection {
            Some(r) => (r.start, r.end),
            None => (self.cursor, self.cursor),
        };
        let start = self.text[..a].rfind('\n').map(|p| p + 1).unwrap_or(0);
        let end = self.text[b..].find('\n').map(|p| b + p).unwrap_or(self.text.len());
        let block = &self.text[start..end];
        let marker = match self.dialect {
            Dialect::Mongo => "//",
            Dialect::Redis => "#",
            _ => "--",
        };
        let all_commented = block.lines().filter(|l| !l.trim().is_empty()).all(|l| l.trim_start().starts_with(marker));
        let new: Vec<String> = block
            .split('\n')
            .map(|l| {
                if all_commented {
                    let indent = l.len() - l.trim_start().len();
                    let rest = l.trim_start().strip_prefix(marker).unwrap_or(l.trim_start());
                    let rest = rest.strip_prefix(' ').unwrap_or(rest);
                    format!("{}{}", &l[..indent], rest)
                } else if l.trim().is_empty() {
                    l.to_string()
                } else {
                    format!("{marker} {l}")
                }
            })
            .collect();
        let new = new.join("\n");
        let delta = new.len() as isize - block.len() as isize;
        if new != block {
            self.push_undo();
        }
        self.text.replace_range(start..end, &new);
        self.version += 1;
        self.job_cache = None;
        let new_end = (end as isize + delta).max(start as isize) as usize;
        self.pending_cursor = Some((new_end, if a != b { Some(start) } else { None }));
    }

    fn layout_job(&mut self, text: &str, p: &Palette, wrap: f32, font: &FontId) -> egui::text::LayoutJob {
        let key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            text.hash(&mut h);
            self.diag_key.hash(&mut h);
            self.typing_diag().hash(&mut h);
            // the theme: without it, switching themes kept the old colors
            // (light grey identifiers on the light background)
            crate::theme::fingerprint(p).hash(&mut h);
            font.size.to_bits().hash(&mut h);
            h.finish()
        };
        if let Some((k, w, job)) = &self.job_cache {
            if *k == key && *w == wrap {
                return job.clone();
            }
        }
        let hidden = self.typing_diag();
        let shown: Vec<&Diagnostic> = self.diagnostics.iter().enumerate().filter(|(i, _)| Some(*i) != hidden).map(|(_, d)| d).collect();
        let mut job = egui::text::LayoutJob { text: text.to_string(), ..Default::default() };
        job.wrap.max_width = wrap;
        let toks = tokenize(text, self.dialect);
        let fmt = |color: Color32, italics: bool, underline: Option<Color32>| TextFormat {
            font_id: font.clone(),
            color,
            italics,
            underline: underline.map(|c| Stroke::new(1.5_f32, c)).unwrap_or(Stroke::NONE),
            ..Default::default()
        };
        for (i, t) in toks.iter().enumerate() {
            let s = t.text(text);
            let next_is_paren = toks[i + 1..].iter().find(|t| t.kind != TokKind::Whitespace).map(|n| n.text(text) == "(").unwrap_or(false);
            let (color, italic) = match t.kind {
                TokKind::Keyword => (p.syn_keyword, false),
                TokKind::String => (p.syn_string, false),
                TokKind::Number => (p.syn_number, false),
                TokKind::Comment => (p.syn_comment, true),
                TokKind::QuotedIdent => (p.syn_quoted, false),
                TokKind::Param => (p.syn_param, false),
                TokKind::Operator | TokKind::Punct => (p.syn_operator, false),
                TokKind::Ident if next_is_paren => (p.syn_function, false),
                TokKind::Ident if self.dialect == Dialect::Mongo && (s == "db" || s.starts_with('$')) => (p.syn_keyword, false),
                _ => (p.syn_ident, false),
            };
            let underline = shown.iter().find(|d| d.range.start <= t.start && t.end <= d.range.end && t.kind != TokKind::Whitespace).map(|d| if d.severity == Severity::Error { p.danger } else { p.warning });
            // a table, column or routine that doesn't exist reads red, not just underlined
            let color = if underline == Some(p.danger) && t.kind != TokKind::Punct { p.danger } else { color };
            job.sections.push(egui::text::LayoutSection { leading_space: 0.0, byte_range: t.start..t.end, format: fmt(color, italic, underline) });
        }
        self.job_cache = Some((key, wrap, job.clone()));
        job
    }

    /// Find every use of the identifier the cursor is on (by token, so
    /// strings, comments and keywords don't count; case-insensitive, quotes
    /// ignored). Only kept when it appears more than once.
    fn refresh_usages(&mut self, active: bool) {
        if !active || self.text.len() > 300_000 {
            self.usages.clear();
            self.usages_key = (u64::MAX, usize::MAX);
            return;
        }
        let key = (self.version, self.cursor);
        if key == self.usages_key {
            return;
        }
        self.usages_key = key;
        self.usages.clear();
        let toks = tokenize(&self.text, self.dialect);
        let is_name = |k: TokKind| matches!(k, TokKind::Ident | TokKind::QuotedIdent);
        let Some(at) = toks.iter().find(|t| is_name(t.kind) && t.start <= self.cursor && self.cursor <= t.end) else { return };
        let name = databug_sql::analyze::unquote(at.text(&self.text));
        if name.is_empty() {
            return;
        }
        let found: Vec<Range<usize>> = toks.iter().filter(|t| is_name(t.kind) && databug_sql::analyze::unquote(t.text(&self.text)).eq_ignore_ascii_case(&name)).take(5000).map(|t| t.start..t.end).collect();
        if found.len() > 1 {
            self.usages = found;
        }
    }

    /// With *Type quotes directly* on, make the quote keys literal on layouts
    /// where they are dead keys (US-International and friends).
    ///
    /// A dead key sends a press and a release with no text in between, so no
    /// text after the press is the sign that the key was dead. The quote is
    /// inserted on release, or as soon as the next key goes down if that
    /// happens first (common when typing quickly). That next key is rewritten
    /// to its plain US character: otherwise the dead key would compose `'s`
    /// into `ś`, or cancel both characters when there is no accented form.
    /// Typing accents still works with the other dead keys, and with AltGr on
    /// layouts that provide it.
    pub fn rewrite_quote_events(&mut self, events: &mut Vec<egui::Event>, focused: bool) {
        if !self.literal_quotes || !focused {
            self.quote_down = None;
            self.pending_quote = false;
            return;
        }
        let mut pending = self.pending_quote;
        let mut quote_down = self.quote_down;
        let old = std::mem::take(events);
        let mut out = Vec::with_capacity(old.len() + 1);
        let mut skip_text = false;
        let mut k = 0;
        while k < old.len() {
            let event = &old[k];
            if skip_text {
                skip_text = false;
                if matches!(event, egui::Event::Text(_)) {
                    k += 1;
                    continue;
                }
            }
            match event {
                egui::Event::Key { key, physical_key, pressed, modifiers, .. } if *key == Key::Quote || *physical_key == Some(Key::Quote) => {
                    if *pressed {
                        // A second quote while one is pending belongs to the
                        // same dead-key sequence, so it must not re-arm the
                        // rewrite for the key after it.
                        let second = pending;
                        pending = false;
                        quote_down = Some((*modifiers, second));
                    } else if let Some((mods, second)) = quote_down.take() {
                        out.push(event.clone());
                        out.push(egui::Event::Text(if mods.shift { "\"".into() } else { "'".into() }));
                        pending = !second;
                        k += 1;
                        continue;
                    }
                    out.push(event.clone());
                }
                egui::Event::Text(t) if quote_down.is_some() => {
                    if t == "'" || t == "\"" {
                        // The layout sent text for the quote itself.
                        quote_down = None;
                        out.push(event.clone());
                    } else if t == "´" || t == "¨" || t == "`" || t == "~" || t == "^" {
                        // The quote key composed with itself; the release
                        // inserts the literal quote instead.
                    } else {
                        quote_down = None;
                        out.push(event.clone());
                    }
                }
                egui::Event::Key { pressed: true, key, physical_key, modifiers, .. } if pending || quote_down.is_some() => {
                    // The next key can go down before the quote is released
                    // when typing quickly. The quote is dead either way, so
                    // insert it now and treat this key as the key after it.
                    if let Some((quote_mods, _)) = quote_down.take() {
                        out.push(egui::Event::Text(if quote_mods.shift { "\"".into() } else { "'".into() }));
                    }
                    pending = false;
                    let plain = if modifiers.ctrl || modifiers.command || modifiers.alt {
                        None
                    } else {
                        plain_key(physical_key.unwrap_or(*key), *modifiers)
                    };
                    if let Some(mut ch) = plain {
                        // Caps Lock isn't in the modifiers: take the case from
                        // the composed text when there is one.
                        if ch.is_ascii_alphabetic() {
                            if let Some(egui::Event::Text(t)) = old.get(k + 1) {
                                if t.chars().next().is_some_and(char::is_uppercase) {
                                    ch = ch.to_ascii_uppercase();
                                }
                            }
                        }
                        out.push(event.clone());
                        out.push(egui::Event::Text(ch.to_string()));
                        if matches!(old.get(k + 1), Some(egui::Event::Text(_))) {
                            skip_text = true;
                        }
                    } else {
                        out.push(event.clone());
                    }
                }
                _ => out.push(event.clone()),
            }
            k += 1;
        }
        *events = out;
        self.pending_quote = pending;
        self.quote_down = quote_down;
    }

    /// Draw the editor. `catalog_gen` changes whenever the catalog is refreshed.
    /// `others`: the schemas of the connection's other databases, by name, for
    /// completing fully qualified names (`otherdb.dbo.customers`).
    #[allow(clippy::too_many_arguments)]
    pub fn show(&mut self, ui: &mut egui::Ui, p: &Palette, catalog: Option<&Catalog>, others: &[(String, &Catalog)], catalog_gen: u64, auto_complete: bool, font_size: f32) {
        let scoped = self.scoped_catalog(catalog, catalog_gen);
        let catalog = scoped.as_deref().or(catalog);
        if self.pending_paste {
            let pasted = ui.input_mut(|i| {
                let mut got = None;
                i.events.retain(|e| match e {
                    egui::Event::Paste(t) if got.is_none() => {
                        got = Some(t.clone());
                        false
                    }
                    _ => true,
                });
                got
            });
            if let Some(t) = pasted {
                self.pending_paste = false;
                self.insert(&t);
            }
        }
        // ---- inspections (recomputed when text or catalog change) ----
        if self.diag_key != (self.version, catalog_gen) && self.text.len() < 300_000 {
            self.diagnostics = inspect(&self.text, catalog, self.dialect);
            self.diag_key = (self.version, catalog_gen);
            self.job_cache = None;
        }

        let has_focus = ui.ctx().memory(|m| m.has_focus(self.id));

        // ---- keys we handle before the text edit sees them ----
        let mut accept: Option<usize> = None;
        let mut explicit_complete = std::mem::take(&mut self.complete_now);
        let mut toggle_comment = false;
        let mut insert_spaces = false;
        let mut do_undo = false;
        let mut do_redo = false;
        if has_focus {
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z)
                    || (!cfg!(target_os = "macos") && i.consume_key(Modifiers::COMMAND, Key::Y))
                {
                    do_redo = true;
                } else if i.consume_key(Modifiers::COMMAND, Key::Z) {
                    do_undo = true;
                }
                if let Some(pop) = self.popup.as_mut() {
                    let n = pop.items.len();
                    if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                        pop.selected = (pop.selected + 1) % n;
                        pop.scroll_to_selected = true;
                    }
                    if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                        pop.selected = (pop.selected + n - 1) % n;
                        pop.scroll_to_selected = true;
                    }
                    if i.consume_key(Modifiers::NONE, Key::PageDown) {
                        pop.selected = (pop.selected + 8).min(n - 1);
                        pop.scroll_to_selected = true;
                    }
                    if i.consume_key(Modifiers::NONE, Key::PageUp) {
                        pop.selected = pop.selected.saturating_sub(8);
                        pop.scroll_to_selected = true;
                    }
                    if i.consume_key(Modifiers::NONE, Key::Enter) || i.consume_key(Modifiers::NONE, Key::Tab) {
                        accept = Some(pop.selected);
                    }
                    if i.consume_key(Modifiers::NONE, Key::Escape) {
                        self.popup = None;
                    }
                } else if i.consume_key(Modifiers::NONE, Key::Tab) {
                    insert_spaces = true;
                }
                if i.consume_key(Modifiers::CTRL, Key::Space) {
                    explicit_complete = true;
                }
                if i.consume_key(Modifiers::COMMAND, Key::Slash) {
                    toggle_comment = true;
                }
                // open the definition of the name at the cursor; Control + F on
                // macOS, where Find is ⌘ + F
                if i.consume_key(Modifiers::COMMAND, Key::B) || (cfg!(target_os = "macos") && i.consume_key(Modifiers::CTRL, Key::F)) {
                    self.goto = Some(self.cursor);
                }
            });
        }
        if self.find.open && (has_focus || self.find_focused(ui.ctx())) {
            let (next, prev, esc) = ui.input_mut(|i| {
                let prev = i.consume_key(Modifiers::SHIFT, Key::F3) || i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::G);
                let next = i.consume_key(Modifiers::NONE, Key::F3) || i.consume_key(Modifiers::COMMAND, Key::G);
                let esc = has_focus && self.popup.is_none() && i.consume_key(Modifiers::NONE, Key::Escape);
                (next, prev, esc)
            });
            if next {
                self.find_step(true);
            }
            if prev {
                self.find_step(false);
            }
            if esc {
                self.close_find();
            }
        }
        if self.find.open {
            ui.horizontal(|ui| self.find_bar(ui, p));
            ui.add_space(2.0);
        }
        if do_undo {
            self.undo();
        } else if do_redo {
            self.redo();
        }
        if let Some(idx) = accept {
            self.accept(idx);
        }
        if toggle_comment {
            self.toggle_comment();
        }
        if insert_spaces {
            self.insert("    ");
        }

        // ---- apply a pending cursor move ----
        if let Some((c, anchor)) = self.pending_cursor.take() {
            let c = c.min(self.text.len());
            let mut state = egui::TextEdit::load_state(ui.ctx(), self.id).unwrap_or_default();
            let primary = CCursor::new(byte_to_char(&self.text, c));
            let range = match anchor {
                Some(a) => CCursorRange::two(CCursor::new(byte_to_char(&self.text, a)), primary),
                None => CCursorRange::one(primary),
            };
            state.cursor.set_char_range(Some(range));
            state.store(ui.ctx(), self.id);
            self.cursor = c;
            if !(self.find.open && self.find_focused(ui.ctx())) {
                self.wants_focus = true;
            }
        }

        let font = FontId::monospace(font_size);
        let line_count = self.text.matches('\n').count() + 1;
        let gutter_w = (line_count.to_string().len().max(2) as f32) * font_size * 0.62 + 26.0;

        // ---- backgrounds from last frame's layout (text unchanged since) ----
        let paint_bg = |ui: &egui::Ui, g: &Galley, origin: Pos2, r: &Range<usize>, text: &str, fill: Color32| {
            let a = byte_to_char(text, r.start);
            let b = byte_to_char(text, r.end);
            let ra = pos_of(g, a);
            let rb = pos_of(g, b);
            let full = Rect::from_min_max(egui::pos2(origin.x - 4.0, origin.y + ra.min.y - 1.0), egui::pos2(ui.max_rect().right(), origin.y + rb.max.y + 1.0));
            ui.painter().rect_filled(full, CornerRadius::same(3), fill);
        };

        self.refresh_usages(has_focus && self.selection.is_none() && !self.find.open);

        let mut changed = false;
        let mut text_rect = Rect::NOTHING;
        egui::ScrollArea::both().drag_to_scroll(false).id_salt(self.id.with("scroll")).auto_shrink([false, false]).show(ui, |ui| {
            if let Some((g, origin)) = self.last_galley.clone() {
                if g.text() == self.text {
                    if let Some(r) = &self.running {
                        paint_bg(ui, &g, origin, r, &self.text, p.accent.gamma_multiply(0.14));
                    } else if let Some(r) = &self.error {
                        paint_bg(ui, &g, origin, r, &self.text, p.danger.gamma_multiply(0.12));
                    }
                    if self.find.open {
                        let cur = self.find.current.and_then(|i| self.find.matches.get(i)).cloned();
                        let top = ui.clip_rect().top() - origin.y - 40.0;
                        let bottom = ui.clip_rect().bottom() - origin.y + 40.0;
                        for m in &self.find.matches {
                            let a = pos_of(&g, byte_to_char(&self.text, m.start));
                            if a.max.y < top {
                                continue;
                            }
                            if a.min.y > bottom {
                                break;
                            }
                            let b = pos_of(&g, byte_to_char(&self.text, m.end));
                            let is_cur = cur.as_ref() == Some(m);
                            let fill = if is_cur { p.warning.gamma_multiply(0.55) } else { p.warning.gamma_multiply(0.22) };
                            let r = if (a.min.y - b.min.y).abs() < 1.0 {
                                Rect::from_min_max(egui::pos2(a.min.x, a.min.y), egui::pos2(b.max.x.max(a.min.x + 2.0), a.max.y))
                            } else {
                                Rect::from_min_max(a.min, egui::pos2(g.rect.right(), a.max.y))
                            }
                            .translate(origin.to_vec2());
                            ui.painter().rect_filled(r, CornerRadius::same(2), fill);
                            if is_cur {
                                ui.painter().rect_stroke(r, CornerRadius::same(2), Stroke::new(1.0_f32, p.warning), egui::StrokeKind::Outside);
                            }
                        }
                    }
                    if has_focus && self.selection.is_none() {
                        let cr = pos_of(&g, byte_to_char(&self.text, self.cursor));
                        let line = Rect::from_min_max(egui::pos2(ui.max_rect().left(), origin.y + cr.min.y), egui::pos2(ui.max_rect().right(), origin.y + cr.max.y));
                        ui.painter().rect_filled(line, CornerRadius::ZERO, p.hover.gamma_multiply(0.7));
                    }
                    // other uses of the name at the cursor, softly
                    if !self.usages.is_empty() {
                        let top = ui.clip_rect().top() - origin.y - 40.0;
                        let bottom = ui.clip_rect().bottom() - origin.y + 40.0;
                        for m in &self.usages {
                            let a = pos_of(&g, byte_to_char(&self.text, m.start));
                            if a.max.y < top {
                                continue;
                            }
                            if a.min.y > bottom {
                                break;
                            }
                            let b = pos_of(&g, byte_to_char(&self.text, m.end));
                            let r = Rect::from_min_max(a.min, egui::pos2(b.max.x.max(a.min.x + 2.0), a.max.y)).translate(origin.to_vec2());
                            // the use the cursor is on reads a little stronger (it sits on the current-line band)
                            let here = m.start <= self.cursor && self.cursor <= m.end;
                            ui.painter().rect_filled(r, CornerRadius::same(2), p.accent.gamma_multiply(if here { 0.32 } else { 0.2 }));
                        }
                    }
                }
            }
            // egui places the cursor on any mouse press, right button included;
            // keep the selection a right-click is about to act on
            let right_press = ui.input(|i| i.pointer.secondary_pressed());
            let (left_press, left_down, shift) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.modifiers.shift));
            let kept_range = if right_press { egui::TextEdit::load_state(ui.ctx(), self.id).and_then(|s| s.cursor.char_range()) } else { None };
            // The layouter borrows `self`, so the buffer is moved out while editing.
            let before_edit = if has_focus && ui.input(|i| !i.events.is_empty()) {
                Some((self.text.clone(), self.cursor, self.selection.clone()))
            } else {
                None
            };
            let mut text = std::mem::take(&mut self.text);
            let id = self.id;
            let out = {
                let mut layouter = |ui: &egui::Ui, s: &str, wrap: f32| {
                    let job = self.layout_job(s, p, wrap, &font);
                    ui.fonts(|f| f.layout_job(job))
                };
                egui::TextEdit::multiline(&mut text)
                    .id(id)
                    .font(font.clone())
                    .code_editor()
                    .frame(false)
                    .lock_focus(true)
                    .desired_width(f32::INFINITY)
                    .desired_rows(12)
                    .margin(Margin { left: gutter_w as i8, right: 8, top: 6, bottom: 40 })
                    .layouter(&mut layouter)
                    .show(ui)
            };
            if out.response.changed() {
                changed = true;
            }
            self.text = text;
            if changed {
                if let Some((prev_text, prev_cursor, prev_sel)) = before_edit {
                    if prev_text != self.text {
                        let delta = (self.text.len() as isize - prev_text.len() as isize).unsigned_abs();
                        let newline_change = self.text.matches('\n').count() != prev_text.matches('\n').count();
                        let coalesce = self
                            .last_typing_undo
                            .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(700))
                            && delta <= 4
                            && !newline_change
                            && !self.undo_stack.is_empty();
                        if !coalesce {
                            self.undo_stack.push(UndoEntry {
                                text: prev_text,
                                cursor: prev_cursor,
                                selection: prev_sel,
                            });
                            trim_undo_stack(&mut self.undo_stack, MAX_UNDO_BYTES);
                        }
                        self.redo_stack.clear();
                        self.last_typing_undo = Some(std::time::Instant::now());
                    }
                }
                self.version += 1;
                self.job_cache = None;
                self.error = None;
            }
            text_rect = out.response.rect;

            let mut cursor_range = out.cursor_range.map(|c| c.as_ccursor_range());
            // short drags: egui only starts a drag after a few pixels, which is
            // more than a letter, so extend the selection as soon as the
            // pointer reaches another character
            if left_press && out.response.hovered() && !shift {
                self.press_anchor = ui.ctx().pointer_interact_pos().map(|pos| out.galley.cursor_from_pos(pos - out.galley_pos).ccursor.index);
            }
            if !left_down {
                self.press_anchor = None;
            }
            if let (Some(anchor), false) = (self.press_anchor, out.response.dragged()) {
                if let Some(pos) = ui.ctx().pointer_latest_pos() {
                    let here = out.galley.cursor_from_pos(pos - out.galley_pos).ccursor.index;
                    if here != anchor {
                        let range = CCursorRange::two(CCursor::new(anchor), CCursor::new(here));
                        let mut state = egui::TextEdit::load_state(ui.ctx(), self.id).unwrap_or_default();
                        state.cursor.set_char_range(Some(range));
                        state.store(ui.ctx(), self.id);
                        cursor_range = Some(range);
                    }
                }
            }
            if let Some(kept) = kept_range.filter(|r| r.primary != r.secondary && out.response.hovered()) {
                let mut state = egui::TextEdit::load_state(ui.ctx(), self.id).unwrap_or_default();
                state.cursor.set_char_range(Some(kept));
                state.store(ui.ctx(), self.id);
                cursor_range = Some(kept);
            }
            if let Some(cr) = cursor_range {
                let a = char_to_byte(&self.text, cr.primary.index);
                let b = char_to_byte(&self.text, cr.secondary.index);
                self.cursor = a;
                self.selection = if a != b { Some(a.min(b)..a.max(b)) } else { None };
            }
            // typing keeps the mark off the current word; moving away shows it
            if changed {
                self.typing_at = Some(self.cursor);
            } else if self.typing_at.is_some_and(|t| t != self.cursor) {
                self.typing_at = None;
                self.job_cache = None;
            }

            // line numbers in the left margin
            let g = &out.galley;
            let origin = out.galley_pos;
            let clip = ui.clip_rect();
            let mut line = 1;
            let mut new_line = true;
            let cur_line = self.line_col().0;
            // an empty line is laid out at the default font's height, not the
            // editor's: center its number on a monospace line, as typed lines are
            let mono_h = ui.fonts(|f| f.row_height(&FontId::monospace(font_size)));
            for row in &g.rows {
                let y = origin.y + row.rect.min.y;
                let h = if row.glyphs.is_empty() { mono_h } else { row.rect.height() };
                if new_line && y + h >= clip.top() && y <= clip.bottom() {
                    let color = if line == cur_line && has_focus { p.muted } else { p.faint };
                    ui.painter().text(egui::pos2(origin.x - 12.0, y + h / 2.0), egui::Align2::RIGHT_CENTER, line.to_string(), FontId::monospace(font_size - 1.0), color);
                }
                if new_line && y > clip.bottom() {
                    break;
                }
                new_line = row.ends_with_newline;
                if new_line {
                    line += 1;
                }
            }

            // Ctrl/⌘ + click opens the definition of the name under the pointer
            let command = ui.input(|i| i.modifiers.command);
            if command {
                if let Some(pos) = out.response.hover_pos() {
                    let c = g.cursor_from_pos(pos - origin);
                    let b = char_to_byte(&self.text, c.ccursor.index);
                    let on_word = self.text[b..].chars().next().map(|ch| ch.is_alphanumeric() || ch == '_').unwrap_or(false);
                    if on_word {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        if out.response.clicked() {
                            self.goto = Some(b);
                        }
                    }
                }
            }

            // hover tooltips for inspections
            if let Some(pos) = out.response.hover_pos() {
                let c = g.cursor_from_pos(pos - origin);
                let b = char_to_byte(&self.text, c.ccursor.index);
                let hidden = self.typing_diag();
                if let Some(d) = self.diagnostics.iter().enumerate().find(|(i, d)| Some(*i) != hidden && d.range.start <= b && b < d.range.end).map(|(_, d)| d) {
                    let color = if d.severity == Severity::Error { p.danger } else { p.warning };
                    let msg = d.message.clone();
                    out.response.clone().on_hover_ui_at_pointer(|ui| {
                        ui.label(RichText::new(msg).color(color));
                    });
                }
            }

            if let Some(m) = self.find.scroll_to.take() {
                let a = pos_of(g, byte_to_char(&self.text, m.start.min(self.text.len())));
                ui.scroll_to_rect(a.translate(origin.to_vec2()).expand2(egui::vec2(40.0, 30.0)), Some(egui::Align::Center));
            }
            if self.wants_focus {
                out.response.request_focus();
                self.wants_focus = false;
            }
            // dragging a selection near or past the top or bottom edge keeps
            // scrolling, so the selection follows the pointer
            if out.response.dragged() {
                if let Some(pos) = ui.ctx().pointer_latest_pos() {
                    let clip = ui.clip_rect();
                    let edge = 18.0;
                    let speed = |d: f32| (d * 0.5).clamp(1.0, 40.0);
                    let dy = if pos.y < clip.top() + edge { speed(clip.top() + edge - pos.y) } else if pos.y > clip.bottom() - edge { -speed(pos.y - (clip.bottom() - edge)) } else { 0.0 };
                    let dx = if pos.x < clip.left() + gutter_w { 0.0 } else if pos.x > clip.right() - edge { -speed(pos.x - (clip.right() - edge)) } else { 0.0 };
                    if dy != 0.0 || dx != 0.0 {
                        ui.scroll_with_delta(egui::vec2(dx, dy));
                        ui.ctx().request_repaint();
                    }
                }
            }

            // right-click menu
            if out.response.secondary_clicked() {
                self.menu_at = out.response.interact_pointer_pos().map(|pos| char_to_byte(&self.text, g.cursor_from_pos(pos - origin).ccursor.index));
            }
            let mut pick = None;
            let has_sel = self.selected_text().is_some() || self.selection.is_some();
            out.response.context_menu(|ui| {
                ui.set_min_width(230.0);
                let key = |k: &str| if cfg!(target_os = "macos") { format!("⌘{k}") } else { format!("Ctrl+{k}") };
                let mut item = |ui: &mut egui::Ui, enabled: bool, label: &str, keys: String, what: MenuPick| {
                    if ui.add_enabled(enabled, egui::Button::new(label).shortcut_text(keys)).clicked() {
                        pick = Some(what);
                        ui.close_menu();
                    }
                };
                item(ui, has_sel, "Cut", key("X"), MenuPick::Cut);
                item(ui, has_sel, "Copy", key("C"), MenuPick::Copy);
                item(ui, true, "Paste", key("V"), MenuPick::Paste);
                item(ui, true, "Select all", key("A"), MenuPick::SelectAll);
                ui.separator();
                item(ui, true, if has_sel { "Run selection" } else { "Run all" }, key("Shift+Enter"), MenuPick::RunScript);
                item(ui, !has_sel, "Run statement at cursor", key("Enter"), MenuPick::Run);
                ui.separator();
                item(ui, true, "Go to definition", key("B"), MenuPick::GoTo);
                item(ui, true, "Find…", key("F"), MenuPick::Find);
                item(ui, true, "Format", "Ctrl+Alt+L".into(), MenuPick::Format);
                item(ui, true, "Toggle comment", key("/"), MenuPick::Comment);
            });
            if let Some(pick) = pick {
                match pick {
                    MenuPick::Cut | MenuPick::Copy => {
                        if let Some(t) = self.selection.clone().and_then(|r| self.text.get(r).map(str::to_string)) {
                            ui.ctx().copy_text(t);
                            if matches!(pick, MenuPick::Cut) {
                                self.insert("");
                            }
                        }
                    }
                    MenuPick::Paste => {
                        self.pending_paste = true;
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                    }
                    MenuPick::SelectAll => self.select(0..self.text.len()),
                    MenuPick::Run => self.request = Some(EditorRequest::Run),
                    MenuPick::RunScript => self.request = Some(EditorRequest::RunScript),
                    MenuPick::GoTo => self.goto = self.menu_at.or(Some(self.cursor)),
                    MenuPick::Find => self.open_find(false),
                    MenuPick::Format => self.request = Some(EditorRequest::Format),
                    MenuPick::Comment => self.toggle_comment(),
                }
                if !matches!(pick, MenuPick::Find) {
                    self.wants_focus = true;
                }
            }
            self.last_galley = Some((out.galley.clone(), origin));
        });

        // ---- completion: open / refresh / close ----
        if explicit_complete {
            self.open_completion(catalog, others, true);
        } else if changed {
            let before = self.text[..self.cursor.min(self.text.len())].chars().next_back();
            let typing_word = before.map(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '$').unwrap_or(false);
            if typing_word && (auto_complete || self.popup.is_some()) {
                self.open_completion(catalog, others, false);
            } else {
                self.popup = None;
            }
        } else if let Some(pop) = &self.popup {
            let on_list = pop.rect.is_some_and(|r| ui.ctx().input(|i| i.pointer.interact_pos().or(i.pointer.hover_pos())).is_some_and(|p| r.contains(p)));
            let lost_focus = !has_focus && !ui.ctx().memory(|m| m.has_focus(self.id)) && !on_list;
            if self.cursor < pop.replace.start || self.cursor > pop.replace.end + 64 || lost_focus {
                self.popup = None;
            }
        }
        self.draw_popup(ui, p, font_size);
        let _ = text_rect;
        // With literal quotes on, the editor handles dead keys itself; keeping
        // XIM/IME on would turn them into Commit("á") events with no key to
        // rewrite. Other text fields still use the IME when they have focus.
        if self.literal_quotes && has_focus {
            ui.ctx().output_mut(|o| o.ime = None);
        }
    }

    fn draw_popup(&mut self, ui: &mut egui::Ui, p: &Palette, font_size: f32) {
        let Some((g, origin)) = self.last_galley.clone() else { return };
        let Some(pop) = self.popup.as_mut() else { return };
        let start_char = byte_to_char(&self.text, pop.replace.start.min(self.text.len()));
        let r = pos_of(&g, start_char);
        let anchor = egui::pos2(origin.x + r.min.x - 26.0, origin.y + r.max.y + 3.0);
        let mut clicked: Option<usize> = None;
        let row_h = 22.0;
        let shown = egui::Area::new(self.id.with("completion"))
            .order(egui::Order::Foreground)
            .fixed_pos(anchor)
            .constrain(true)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).fill(p.raised).inner_margin(Margin::same(4)).show(ui, |ui| {
                    ui.set_width(420.0);
                    let visible = pop.items.len().min(10);
                    egui::ScrollArea::vertical().drag_to_scroll(false).max_height(row_h * visible as f32 + 2.0).auto_shrink([false, true]).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for (i, item) in pop.items.iter().enumerate() {
                            let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), row_h), Sense::click());
                            let selected = i == pop.selected;
                            if selected {
                                ui.painter().rect_filled(rect, CornerRadius::same(4), p.selection);
                                if pop.scroll_to_selected {
                                    resp.scroll_to_me(None);
                                }
                            } else if resp.hovered() {
                                ui.painter().rect_filled(rect, CornerRadius::same(4), p.hover);
                            }
                            let (badge, color) = kind_badge(item.kind, p);
                            let b_rect = Rect::from_center_size(egui::pos2(rect.left() + 13.0, rect.center().y), egui::vec2(16.0, 16.0));
                            ui.painter().rect_filled(b_rect, CornerRadius::same(4), color.gamma_multiply(0.22));
                            ui.painter().text(b_rect.center(), egui::Align2::CENTER_CENTER, badge, FontId::proportional(10.5), color);
                            let label_galley = ui.painter().layout_no_wrap(item.label.clone(), FontId::monospace(font_size - 0.5), p.text);
                            let lw = label_galley.size().x;
                            ui.painter().galley(egui::pos2(rect.left() + 28.0, rect.center().y - label_galley.size().y / 2.0), label_galley, p.text);
                            let max_detail = (rect.width() - lw - 48.0).max(0.0);
                            if max_detail > 30.0 {
                                let detail: String = item.detail.chars().take((max_detail / 6.5) as usize).collect();
                                ui.painter().text(egui::pos2(rect.right() - 8.0, rect.center().y), egui::Align2::RIGHT_CENTER, detail, FontId::proportional(11.5), p.muted);
                            }
                            if resp.clicked() {
                                clicked = Some(i);
                            }
                        }
                    });
                    pop.scroll_to_selected = false;
                    ui.add_space(2.0);
                    ui.label(RichText::new("↑↓ to move · Enter or Tab to insert · Esc to close").size(10.5).color(p.faint));
                });
            });
        pop.rect = Some(shown.response.rect);
        if let Some(i) = clicked {
            self.accept(i);
            self.wants_focus = true;
        }
    }
}

fn kind_badge(k: ItemKind, p: &Palette) -> (&'static str, Color32) {
    match k {
        ItemKind::Column => ("c", p.syn_function),
        ItemKind::Table => ("t", p.accent),
        ItemKind::View => ("v", p.syn_quoted),
        ItemKind::Schema => ("s", p.warning),
        ItemKind::Alias => ("a", p.syn_number),
        ItemKind::Join => ("⋈", p.success),
        ItemKind::Function => ("ƒ", p.syn_function),
        ItemKind::Keyword => ("k", p.syn_keyword),
        ItemKind::Method => ("m", p.syn_function),
        ItemKind::Operator => ("$", p.syn_param),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One frame: the editor on the left, a button on the right (Run).
    fn frame(ctx: &egui::Context, ed: &mut Editor, events: Vec<egui::Event>) -> bool {
        frame_with(ctx, ed, events, None)
    }

    fn frame_with(ctx: &egui::Context, ed: &mut Editor, mut events: Vec<egui::Event>, cat: Option<&Catalog>) -> bool {
        let p = crate::theme::palette(crate::theme::ThemeKind::Dark, &Default::default());
        ed.rewrite_quote_events(&mut events, true);
        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 500.0))), events, ..Default::default() };
        let mut clicked = false;
        let _ = ctx.run(input, |ctx| {
            egui::SidePanel::right("run").exact_width(200.0).show(ctx, |ui| {
                clicked = ui.add_sized([120.0, 40.0], egui::Button::new("Run")).clicked();
            });
            egui::CentralPanel::default().show(ctx, |ui| ed.show(ui, &p, cat, &[], 1, false, 14.0));
        });
        clicked
    }

    fn click(ctx: &egui::Context, ed: &mut Editor, pos: Pos2) -> bool {
        let mut hit = false;
        for ev in [
            vec![egui::Event::PointerMoved(pos)],
            vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() }],
            vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() }],
        ] {
            hit |= frame(ctx, ed, ev);
        }
        hit
    }

    #[test]
    fn clicking_a_suggestion_inserts_it() {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "", "");
        let mut ed = Editor::new(egui::Id::new("ed"), "SELECT * FROM t ORD".into(), Dialect::Postgres);
        ed.focus();
        for _ in 0..3 {
            frame(&ctx, &mut ed, vec![]);
        }
        ed.cursor = ed.text.len();
        ed.pending_cursor = Some((ed.text.len(), None));
        frame(&ctx, &mut ed, vec![]);
        ed.complete_now = true;
        for _ in 0..2 {
            frame(&ctx, &mut ed, vec![]);
        }
        let pop = ed.popup.as_ref().expect("the list didn't open");
        let i = pop.items.iter().position(|it| it.label == "ORDER BY").expect("no ORDER BY");
        let rect = pop.rect.expect("the list wasn't drawn");
        // rows are 22 high, after the list's 4px margin
        let pos = Pos2::new(rect.left() + 60.0, rect.top() + 4.0 + 22.0 * i as f32 + 11.0);
        click(&ctx, &mut ed, pos);
        frame(&ctx, &mut ed, vec![]);
        assert_eq!(ed.text, "SELECT * FROM t ORDER BY");
        assert!(ed.popup.is_none());
    }

    #[test]
    fn the_selection_survives_clicking_run() {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "", "");
        let mut ed = Editor::new(egui::Id::new("ed"), "SELECT 1;\nSELECT 2;\n".into(), Dialect::Postgres);
        for _ in 0..3 {
            frame(&ctx, &mut ed, vec![]);
        }
        // select "SELECT 2;"
        let mut state = egui::TextEdit::load_state(&ctx, ed.id).unwrap_or_default();
        state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(10), CCursor::new(19))));
        state.store(&ctx, ed.id);
        for _ in 0..2 {
            frame(&ctx, &mut ed, vec![]);
        }
        assert_eq!(ed.selected_text(), Some("SELECT 2;"));
        // clicking Run takes the focus; the app then hands it back
        assert!(click(&ctx, &mut ed, Pos2::new(800.0, 30.0)), "Run wasn't clicked");
        ed.focus();
        for _ in 0..2 {
            frame(&ctx, &mut ed, vec![]);
        }
        assert!(ctx.memory(|m| m.has_focus(ed.id)), "the editor didn't get the focus back");
        assert_eq!(ed.selected_text(), Some("SELECT 2;"));
        let kept = egui::TextEdit::load_state(&ctx, ed.id).and_then(|s| s.cursor.char_range()).map(|r| r.primary.index.min(r.secondary.index)..r.primary.index.max(r.secondary.index));
        assert_eq!(kept, Some(10..19), "the highlight is gone");
    }

    #[test]
    fn an_unknown_name_turns_red_only_once_the_word_is_done() {
        use databug_core::{SchemaInfo, TableInfo};
        let cat = Catalog { vocabulary: None, default_schema: "public".into(), introspected_at: 1, schemas: vec![SchemaInfo { name: "public".into(), tables: vec![TableInfo::new("orders", databug_core::ObjectKind::Table)], objects: vec![] }] };
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "", "");
        let mut ed = Editor::new(egui::Id::new("ed2"), String::new(), Dialect::Postgres);
        for _ in 0..3 {
            frame_with(&ctx, &mut ed, vec![], Some(&cat));
        }
        let errors = |ed: &Editor| ed.diagnostics().iter().filter(|d| d.severity == Severity::Error).count();
        let typed = |ed: &mut Editor, text: &str| {
            for ch in text.chars() {
                frame_with(&ctx, ed, vec![egui::Event::Text(ch.to_string())], Some(&cat));
            }
            frame_with(&ctx, ed, vec![], Some(&cat));
        };
        typed(&mut ed, "SELECT * FROM ordrs");
        assert_eq!(errors(&ed), 0, "marked while still typing the word");
        typed(&mut ed, " ");
        assert_eq!(errors(&ed), 1, "not marked after a space");
        typed(&mut ed, "WHERE 1=1;");
        assert_eq!(errors(&ed), 1);
        // a known table never shows, a cursor move shows the word being typed
        let mut ed = Editor::new(egui::Id::new("ed3"), String::new(), Dialect::Postgres);
        for _ in 0..3 {
            frame_with(&ctx, &mut ed, vec![], Some(&cat));
        }
        typed(&mut ed, "SELECT * FROM orders");
        assert_eq!(errors(&ed), 0);
        typed(&mut ed, " JOIN custs");
        assert_eq!(errors(&ed), 0);
        frame_with(&ctx, &mut ed, vec![egui::Event::Key { key: egui::Key::ArrowLeft, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }], Some(&cat));
        frame_with(&ctx, &mut ed, vec![], Some(&cat));
        assert_eq!(errors(&ed), 1, "not marked after moving the cursor");
    }

    /// A key event as egui-winit makes it for a dead quote key: the logical
    /// key is `Quote` and there is no `Text` event after the press.
    fn quote_key(pressed: bool, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key { key: Key::Quote, physical_key: Some(Key::Quote), pressed, repeat: false, modifiers }
    }

    fn key(key: Key, physical: Key, pressed: bool, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key { key, physical_key: Some(physical), pressed, repeat: false, modifiers }
    }

    fn editor_with_focus(id: &str) -> (egui::Context, Editor) {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "", "");
        let mut ed = Editor::new(egui::Id::new(id), String::new(), Dialect::Postgres);
        for _ in 0..3 {
            frame(&ctx, &mut ed, vec![]);
        }
        (ctx, ed)
    }

    #[test]
    fn literal_quotes_keep_dead_key_quotes_plain() {
        let (ctx, mut ed) = editor_with_focus("literal-quotes");
        ed.set_literal_quotes(true);
        // ' pressed on a dead-key layout: press and release, no text
        frame(&ctx, &mut ed, vec![quote_key(true, Modifiers::NONE), quote_key(false, Modifiers::NONE)]);
        // then a, which the layout would compose to á
        frame(
            &ctx,
            &mut ed,
            vec![key(Key::A, Key::A, true, Modifiers::NONE), egui::Event::Text("á".into()), key(Key::A, Key::A, false, Modifiers::NONE)],
        );
        assert_eq!(ed.text, "'a", "a dead quote key must type ' and not compose the next letter");
    }

    #[test]
    fn literal_quotes_keep_a_space_after_the_quote() {
        let (ctx, mut ed) = editor_with_focus("literal-quotes-space");
        ed.set_literal_quotes(true);
        frame(&ctx, &mut ed, vec![quote_key(true, Modifiers::NONE), quote_key(false, Modifiers::NONE)]);
        // space is also the dead-key commit: the quote is already there, so it
        // has to become a real space instead of a second quote
        frame(&ctx, &mut ed, vec![key(Key::Space, Key::Space, true, Modifiers::NONE), egui::Event::Text("'".into()), key(Key::Space, Key::Space, false, Modifiers::NONE)]);
        assert_eq!(ed.text, "' ");
    }

    #[test]
    fn literal_quotes_recover_a_cancelled_composition() {
        let (ctx, mut ed) = editor_with_focus("literal-quotes-b");
        ed.set_literal_quotes(true);
        frame(&ctx, &mut ed, vec![quote_key(true, Modifiers::NONE), quote_key(false, Modifiers::NONE)]);
        // ' + b has no accented form on X11: winit sends the b with no text
        frame(&ctx, &mut ed, vec![key(Key::B, Key::B, true, Modifiers::NONE), key(Key::B, Key::B, false, Modifiers::NONE)]);
        assert_eq!(ed.text, "'b", "the b after a dead quote must not disappear");
    }

    #[test]
    fn literal_quotes_handle_the_next_key_before_the_quote_release() {
        let (ctx, mut ed) = editor_with_focus("literal-quotes-overlap");
        ed.set_literal_quotes(true);
        // Typing quickly: a goes down before ' is released, and the layout
        // commits the composed á while the quote is still down.
        frame(
            &ctx,
            &mut ed,
            vec![
                quote_key(true, Modifiers::NONE),
                key(Key::A, Key::A, true, Modifiers::NONE),
                egui::Event::Text("á".into()),
                quote_key(false, Modifiers::NONE),
                key(Key::A, Key::A, false, Modifiers::NONE),
            ],
        );
        assert_eq!(ed.text, "'a", "a key pressed before the quote release must not lose the quote");
    }

    #[test]
    fn literal_quotes_handle_the_next_key_before_a_shifted_quote_release() {
        let shift = Modifiers { shift: true, ..Default::default() };
        let (ctx, mut ed) = editor_with_focus("literal-quotes-overlap-shift");
        ed.set_literal_quotes(true);
        frame(
            &ctx,
            &mut ed,
            vec![
                quote_key(true, shift),
                key(Key::A, Key::A, true, shift),
                egui::Event::Text("Á".into()),
                quote_key(false, shift),
                key(Key::A, Key::A, false, shift),
            ],
        );
        assert_eq!(ed.text, "\"A", "the shifted quote must stay literal when the next key overlaps");
    }

    #[test]
    fn literal_quotes_handle_an_overlapping_cancelled_composition() {
        let (ctx, mut ed) = editor_with_focus("literal-quotes-overlap-b");
        ed.set_literal_quotes(true);
        // ' + b cancels both characters on X11: there is no composed text to
        // rewrite, but the b itself still has to be typed after the quote.
        frame(
            &ctx,
            &mut ed,
            vec![
                quote_key(true, Modifiers::NONE),
                key(Key::B, Key::B, true, Modifiers::NONE),
                quote_key(false, Modifiers::NONE),
                key(Key::B, Key::B, false, Modifiers::NONE),
            ],
        );
        assert_eq!(ed.text, "'b", "the overlapping key must not be lost when the composition is cancelled");
    }

    #[test]
    fn real_quotes_are_not_doubled() {
        let (ctx, mut ed) = editor_with_focus("literal-quotes-real");
        ed.set_literal_quotes(true);
        // a plain US layout sends the quote as text, not as a dead key
        frame(&ctx, &mut ed, vec![quote_key(true, Modifiers::NONE), egui::Event::Text("'".into()), quote_key(false, Modifiers::NONE)]);
        assert_eq!(ed.text, "'");
    }

    #[test]
    fn dead_quotes_still_compose_when_the_setting_is_off() {
        let (ctx, mut ed) = editor_with_focus("literal-quotes-off");
        frame(&ctx, &mut ed, vec![quote_key(true, Modifiers::NONE), quote_key(false, Modifiers::NONE)]);
        frame(
            &ctx,
            &mut ed,
            vec![key(Key::A, Key::A, true, Modifiers::NONE), egui::Event::Text("á".into()), key(Key::A, Key::A, false, Modifiers::NONE)],
        );
        assert_eq!(ed.text, "á");
    }

    #[test]
    fn undo_redo_preserves_programmatic_edits() {
        let mut ed = Editor::new(egui::Id::new("undo-prog"), "select id from users".into(), Dialect::Postgres);
        let original = ed.text.clone();

        // 1. Format (via set_text)
        let formatted = databug_sql::format_sql(&ed.text, ed.dialect);
        assert_ne!(formatted, original);
        ed.set_text(formatted.clone());
        assert_eq!(ed.text, formatted);

        // 2. Toggle comment
        ed.selection = Some(0..ed.text.len());
        ed.toggle_comment();
        let commented = ed.text.clone();
        assert!(commented.starts_with("-- "));

        // 3. Find / Replace (replace_all)
        ed.find.query = "users".into();
        ed.find.replace = "accounts".into();
        assert_eq!(ed.replace_all(), 1);
        let replaced = ed.text.clone();
        assert!(replaced.contains("accounts"));

        // 4. Rename (via set_text)
        let renamed = replaced.replace("accounts", "members");
        ed.set_text(renamed.clone());
        assert!(ed.text.contains("members"));

        // Undo back through all 4 steps
        assert!(ed.undo());
        assert_eq!(ed.text, replaced);
        assert!(ed.undo());
        assert_eq!(ed.text, commented);
        assert!(ed.undo());
        assert_eq!(ed.text, formatted);
        assert!(ed.undo());
        assert_eq!(ed.text, original);
        assert!(!ed.undo());

        // Redo forward through all 4 steps
        assert!(ed.redo());
        assert_eq!(ed.text, formatted);
        assert!(ed.redo());
        assert_eq!(ed.text, commented);
        assert!(ed.redo());
        assert_eq!(ed.text, replaced);
        assert!(ed.redo());
        assert_eq!(ed.text, renamed);
        assert!(!ed.redo());
    }

    #[test]
    fn undo_redo_shortcuts_work_with_text_edit_and_replace_current() {
        let (ctx, mut ed) = editor_with_focus("undo-shortcuts");
        frame(&ctx, &mut ed, vec![egui::Event::Text("SELECT a, a".into())]);
        assert_eq!(ed.text, "SELECT a, a");

        // Replace first occurrence via Find/Replace
        ed.find.query = "a".into();
        ed.find.replace = "b".into();
        ed.find_step(true);
        ed.replace_current();
        assert_eq!(ed.text, "SELECT b, a");

        // Cmd/Ctrl+Z undoes replace_current
        frame(&ctx, &mut ed, vec![key(Key::Z, Key::Z, true, Modifiers::COMMAND)]);
        assert_eq!(ed.text, "SELECT a, a");

        // Cmd/Ctrl+Z again undoes the typed text
        frame(&ctx, &mut ed, vec![key(Key::Z, Key::Z, true, Modifiers::COMMAND)]);
        assert_eq!(ed.text, "");

        // Cmd/Ctrl+Shift+Z redoes typing, then redoes replace_current
        frame(&ctx, &mut ed, vec![key(Key::Z, Key::Z, true, Modifiers::COMMAND | Modifiers::SHIFT)]);
        assert_eq!(ed.text, "SELECT a, a");
        frame(&ctx, &mut ed, vec![key(Key::Z, Key::Z, true, Modifiers::COMMAND | Modifiers::SHIFT)]);
        assert_eq!(ed.text, "SELECT b, a");
    }

    #[test]
    fn undo_stack_evicts_oldest_snapshots_over_byte_budget() {
        let chunk = 5 * 1024 * 1024;
        let mut ed = Editor::new(egui::Id::new("undo-bytes"), "a".repeat(chunk), Dialect::Postgres);
        ed.set_text("b".repeat(chunk));
        ed.set_text("c".repeat(chunk));
        ed.set_text("d".repeat(chunk));
        ed.set_text("e".repeat(chunk));

        // 4 snapshots of 5 MiB would be 20 MiB > 16 MiB, so the oldest ("a") is evicted
        assert_eq!(ed.undo_stack.len(), 3);
        let total_bytes: usize = ed.undo_stack.iter().map(|e| e.text.len()).sum();
        assert!(total_bytes <= MAX_UNDO_BYTES);
        assert!(ed.undo());
        assert!(ed.text.starts_with('d'));
        assert!(ed.undo());
        assert!(ed.text.starts_with('c'));
        assert!(ed.undo());
        assert!(ed.text.starts_with('b'));
        assert!(!ed.undo());

        // A single snapshot larger than MAX_UNDO_BYTES is still kept so undo works
        let mut big = Editor::new(
            egui::Id::new("undo-single-big"),
            "x".repeat(MAX_UNDO_BYTES + 1024),
            Dialect::Postgres,
        );
        big.set_text("small".into());
        assert_eq!(big.undo_stack.len(), 1);
        assert!(big.undo());
        assert_eq!(big.text.len(), MAX_UNDO_BYTES + 1024);
    }
}
