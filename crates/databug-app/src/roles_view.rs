//! PostgreSQL users and roles: list them, create, edit and drop them, and
//! grant or revoke privileges. Reads and changes go through a connection of
//! the tool's own, so role passwords never reach a query console, the output
//! log or the query history.

use crate::theme::{bold, Palette};
use databug_core::ConnectionConfig;
use databug_drivers::{DbConnection, ExecOptions, Sink};
use databug_sql::roles::{self, Grantable, ObjClass, Role};
use eframe::egui::{self, Color32, FontId, RichText};
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::Arc;

type Shared = Arc<tokio::sync::Mutex<Option<Box<dyn DbConnection>>>>;

enum Msg {
    Roles(Result<Vec<Role>, String>),
    Privileges { role: String, schema: String, result: Result<Vec<Grantable>, String> },
    /// Statements ran (or failed and were rolled back).
    Done(Result<String, String>),
}

pub enum RolesAction {
    None,
    /// Open statements in a query console: (title, script).
    Script(String, String),
}

/// The create / edit dialog. `old` is `None` for a new role.
struct EditRole {
    old: Option<Role>,
    role: Role,
    password: String,
    limit: String,
    confirm: bool,
}

struct DropRole {
    name: String,
    reassign: bool,
    to: String,
    typed: String,
}

pub struct RolesView {
    pub conn_id: String,
    cfg: ConnectionConfig,
    password: Option<String>,
    ssh_secret: Option<String>,
    rt: tokio::runtime::Handle,
    conn: Shared,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    busy: bool,
    error: Option<String>,
    status: String,
    roles: Vec<Role>,
    filter: String,
    selected: Option<String>,
    schema: String,
    /// Privileges of `selected` in `schema`, once loaded.
    objects: Option<(String, String, Vec<Grantable>)>,
    /// Checkbox state by object index, for objects the user changed.
    wanted: BTreeMap<usize, Vec<String>>,
    wide_class: ObjClass,
    wide_privs: Vec<&'static str>,
    wide_future: bool,
    confirm: bool,
    edit: Option<EditRole>,
    drop: Option<DropRole>,
}

enum Job {
    Roles,
    Privileges { role: String, schema: String },
    Exec { stmts: Vec<String>, what: String },
}

/// Run a job on the tool's connection, connecting first if needed; an error
/// drops the connection so the next job reconnects.
async fn run_job(shared: Shared, cfg: ConnectionConfig, pw: Option<String>, ssh: Option<String>, job: Job) -> Msg {
    let mut guard = shared.lock().await;
    if guard.is_none() {
        match databug_drivers::connect_with(&cfg, pw.as_deref(), ssh.as_deref()).await {
            Ok(c) => *guard = Some(c),
            Err(e) => {
                let e = format!("{e:#}");
                return match job {
                    Job::Roles => Msg::Roles(Err(e)),
                    Job::Privileges { role, schema } => Msg::Privileges { role, schema, result: Err(e) },
                    Job::Exec { .. } => Msg::Done(Err(e)),
                };
            }
        }
    }
    let conn = guard.as_mut().unwrap();
    let (failed, msg): (bool, Msg) = match job {
        Job::Roles => {
            let r = databug_drivers::collect(&mut **conn, roles::ROLES_SQL).await.map(|rows| roles::parse_roles(&rows)).map_err(|e| format!("{e:#}"));
            (r.is_err(), Msg::Roles(r))
        }
        Job::Privileges { role, schema } => {
            let r = databug_drivers::collect(&mut **conn, &roles::privileges_sql(&role, &schema)).await.map(|rows| roles::parse_privileges(&rows)).map_err(|e| format!("{e:#}"));
            (r.is_err(), Msg::Privileges { role, schema, result: r })
        }
        Job::Exec { stmts, what } => {
            let r = run_all(conn, &stmts).await.map(|_| what).map_err(|e| format!("{e:#}"));
            (r.is_err(), Msg::Done(r))
        }
    };
    if failed {
        *guard = None;
    }
    msg
}

/// Run statements in one transaction: all of them, or none.
async fn run_all(conn: &mut Box<dyn DbConnection>, stmts: &[String]) -> anyhow::Result<()> {
    let sink: Sink = Arc::new(|_| {});
    let opts = ExecOptions::default();
    conn.execute("BEGIN", &opts, &sink).await?;
    for s in stmts {
        if let Err(e) = conn.execute(s, &opts, &sink).await {
            let _ = conn.execute("ROLLBACK", &opts, &sink).await;
            return Err(e);
        }
    }
    conn.execute("COMMIT", &opts, &sink).await
}

fn script_text(stmts: &[String]) -> String {
    stmts.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n")
}

impl RolesView {
    pub fn new(cfg: ConnectionConfig, password: Option<String>, ssh_secret: Option<String>, rt: tokio::runtime::Handle) -> Self {
        let (tx, rx) = mpsc::channel();
        RolesView {
            conn_id: cfg.id.clone(),
            cfg,
            password,
            ssh_secret,
            rt,
            conn: Arc::default(),
            tx,
            rx,
            busy: false,
            error: None,
            status: String::new(),
            roles: Vec::new(),
            filter: String::new(),
            selected: None,
            schema: "public".into(),
            objects: None,
            wanted: BTreeMap::new(),
            wide_class: ObjClass::Table,
            wide_privs: Vec::new(),
            wide_future: false,
            confirm: false,
            edit: None,
            drop: None,
        }
    }

    fn spawn(&mut self, ctx: &egui::Context, job: Job) {
        let (shared, cfg, pw, ssh, tx, ctx) = (self.conn.clone(), self.cfg.clone(), self.password.clone(), self.ssh_secret.clone(), self.tx.clone(), ctx.clone());
        self.busy = true;
        self.rt.spawn(async move {
            let _ = tx.send(run_job(shared, cfg, pw, ssh, job).await);
            ctx.request_repaint();
        });
    }

    pub fn load(&mut self, ctx: &egui::Context) {
        self.spawn(ctx, Job::Roles);
    }

    fn load_privileges(&mut self, ctx: &egui::Context, role: String) {
        self.wanted.clear();
        self.wide_privs.clear();
        let schema = self.schema.clone();
        self.spawn(ctx, Job::Privileges { role, schema });
    }

    fn execute(&mut self, ctx: &egui::Context, stmts: Vec<String>, what: String) {
        self.error = None;
        self.spawn(ctx, Job::Exec { stmts, what });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.rx.try_recv() {
            self.busy = false;
            match m {
                Msg::Roles(Ok(r)) => {
                    self.roles = r;
                    if self.selected.as_ref().is_some_and(|s| !self.roles.iter().any(|r| &r.name == s)) {
                        self.selected = None;
                        self.objects = None;
                    }
                }
                Msg::Privileges { role, schema, result: Ok(o) } => self.objects = Some((role, schema, o)),
                Msg::Roles(Err(e)) | Msg::Privileges { result: Err(e), .. } => self.error = Some(e),
                Msg::Done(Ok(what)) => {
                    self.status = what;
                    self.confirm = false;
                    self.load(ctx);
                    if let Some(r) = self.selected.clone() {
                        self.load_privileges(ctx, r);
                    }
                }
                Msg::Done(Err(e)) => self.error = Some(format!("Nothing was changed (rolled back): {e}")),
            }
        }
    }

    fn can_change(&self) -> bool {
        !self.cfg.read_only && !self.busy
    }

    pub fn show(&mut self, ui: &mut egui::Ui, p: &Palette) -> RolesAction {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        let mut action = RolesAction::None;
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("Users and roles · {}", self.cfg.name)).font(bold(15.0)));
            if self.cfg.production {
                crate::toolbar::badge(ui, p.danger, "PRODUCTION");
            }
            if self.cfg.read_only {
                crate::toolbar::badge(ui, p.muted, "Read-only");
            }
            if ui.add_enabled(!self.busy, egui::Button::new("Refresh")).clicked() {
                self.load(&ctx);
                if let Some(r) = self.selected.clone() {
                    self.load_privileges(&ctx, r);
                }
            }
            if ui.add_enabled(self.can_change(), egui::Button::new("New role…")).clicked() {
                self.edit = Some(EditRole { old: None, role: Role::default(), password: String::new(), limit: "-1".into(), confirm: false });
            }
            if self.busy {
                ui.spinner();
            }
            if !self.status.is_empty() {
                ui.label(RichText::new(&self.status).color(p.success));
            }
        });
        if let Some(e) = &self.error {
            crate::theme::error_text(ui, p, e, 12.5);
        }
        ui.separator();
        let mut pick: Option<String> = None;
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(250.0);
                crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut self.filter).hint_text("Filter roles"), 240.0, crate::theme::FIELD_H);
                egui::ScrollArea::vertical().id_salt("roles-list").auto_shrink([false, false]).show(ui, |ui| {
                    let f = self.filter.to_lowercase();
                    for r in self.roles.iter().filter(|r| r.name.to_lowercase().contains(&f)) {
                        let mut text = r.name.clone();
                        if r.superuser {
                            text.push_str("   superuser");
                        } else if !r.login {
                            text.push_str("   group");
                        }
                        if ui.selectable_label(self.selected.as_ref() == Some(&r.name), text).clicked() {
                            pick = Some(r.name.clone());
                        }
                    }
                });
            });
            ui.separator();
            ui.vertical(|ui| {
                if let Some(a) = self.details(ui, p, &ctx) {
                    action = a;
                }
            });
        });
        if let Some(name) = pick {
            self.selected = Some(name.clone());
            self.objects = None;
            self.status.clear();
            self.load_privileges(&ctx, name);
        }
        if let Some(a) = self.edit_window(&ctx, p) {
            action = a;
        }
        if let Some(a) = self.drop_window(&ctx, p) {
            action = a;
        }
        action
    }

    fn details(&mut self, ui: &mut egui::Ui, p: &Palette, ctx: &egui::Context) -> Option<RolesAction> {
        let Some(role) = self.selected.as_ref().and_then(|n| self.roles.iter().find(|r| &r.name == n)).cloned() else {
            ui.label(RichText::new("Pick a role to see its attributes and privileges.").color(p.muted));
            return None;
        };
        let mut action = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new(&role.name).font(bold(14.0)));
            if ui.add_enabled(self.can_change(), egui::Button::new("Edit…")).clicked() {
                self.edit = Some(EditRole { limit: role.conn_limit.to_string(), old: Some(role.clone()), role: role.clone(), password: String::new(), confirm: false });
            }
            if ui.add_enabled(self.can_change(), egui::Button::new("Drop…")).clicked() {
                self.drop = Some(DropRole { name: role.name.clone(), reassign: false, to: String::new(), typed: String::new() });
            }
        });
        let attrs: Vec<&str> = [
            (role.login, "can log in"),
            (role.superuser, "superuser"),
            (role.createdb, "create databases"),
            (role.createrole, "create roles"),
            (role.inherit, "inherits"),
            (role.replication, "replication"),
            (role.bypassrls, "bypasses RLS"),
        ]
        .into_iter()
        .filter_map(|(on, t)| on.then_some(t))
        .collect();
        let limit = if role.conn_limit < 0 { "no connection limit".to_string() } else { format!("{} connections at most", role.conn_limit) };
        let until = role.valid_until.as_deref().map(|v| format!(" · password valid until {v}")).unwrap_or_default();
        ui.label(RichText::new(format!("{} · {limit}{until}", if attrs.is_empty() { "no attributes".to_string() } else { attrs.join(", ") })).color(p.muted));
        ui.label(RichText::new(if role.member_of.is_empty() { "Member of no roles".to_string() } else { format!("Member of {}", role.member_of.join(", ")) }).color(p.muted));
        ui.add_space(8.0);
        ui.label(RichText::new("Privileges").font(bold(13.5)));
        let Some((for_role, for_schema, objects)) = self.objects.clone().filter(|(r, _, _)| *r == role.name) else {
            ui.label(RichText::new("Loading…").color(p.faint));
            return None;
        };
        let schemas: Vec<String> = objects.iter().filter(|o| o.class == ObjClass::Schema).map(|o| o.name.clone()).collect();
        let mut new_schema = None;
        ui.horizontal(|ui| {
            ui.label("Objects in schema");
            egui::ComboBox::from_id_salt("roles-schema").selected_text(&for_schema).show_ui(ui, |ui| {
                for s in &schemas {
                    if ui.selectable_label(*s == for_schema, s).clicked() {
                        new_schema = Some(s.clone());
                    }
                }
            });
            ui.label(RichText::new("Only privileges granted to this role directly; owners hold theirs by default").size(11.5).color(p.faint));
        });
        if let Some(s) = new_schema {
            self.schema = s;
            self.load_privileges(ctx, for_role.clone());
            return None;
        }
        let editable = self.can_change();
        egui::ScrollArea::vertical().id_salt("roles-privs").max_height(ui.available_height() - 260.0).auto_shrink([false, true]).show(ui, |ui| {
            egui::Grid::new("roles-grid").striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
                let mut last = None;
                for (i, o) in objects.iter().enumerate() {
                    if last != Some(o.class) {
                        last = Some(o.class);
                        ui.label(RichText::new(o.class.keyword().to_lowercase()).color(p.muted));
                        for priv_name in o.class.privileges() {
                            ui.label(RichText::new(*priv_name).size(11.0).color(p.muted));
                        }
                        ui.end_row();
                    }
                    let label = if o.class == ObjClass::Function { format!("{}({})", o.name, o.args) } else { o.name.clone() };
                    ui.label(RichText::new(label).font(FontId::monospace(12.0)));
                    for priv_name in o.class.privileges() {
                        let current = self.wanted.get(&i).unwrap_or(&o.held);
                        let mut on = current.iter().any(|h| h == priv_name);
                        if ui.add_enabled(editable, egui::Checkbox::without_text(&mut on)).changed() {
                            let w = self.wanted.entry(i).or_insert_with(|| o.held.clone());
                            if on {
                                w.push(priv_name.to_string());
                            } else {
                                w.retain(|h| h != priv_name);
                            }
                        }
                    }
                    ui.end_row();
                }
            });
        });
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("Grant on all");
            egui::ComboBox::from_id_salt("roles-wide").selected_text(match self.wide_class {
                ObjClass::Sequence => "sequences",
                ObjClass::Function => "functions",
                _ => "tables",
            })
            .show_ui(ui, |ui| {
                for (c, t) in [(ObjClass::Table, "tables"), (ObjClass::Sequence, "sequences"), (ObjClass::Function, "functions")] {
                    if ui.selectable_label(self.wide_class == c, t).clicked() && self.wide_class != c {
                        self.wide_class = c;
                        self.wide_privs.clear();
                    }
                }
            });
            ui.label(format!("in {for_schema}:"));
            for priv_name in self.wide_class.privileges() {
                let mut on = self.wide_privs.contains(priv_name);
                if crate::theme::checkbox(ui, p, &mut on, *priv_name).changed() {
                    if on {
                        self.wide_privs.push(priv_name);
                    } else {
                        self.wide_privs.retain(|x| x != priv_name);
                    }
                }
            }
            crate::theme::checkbox(ui, p, &mut self.wide_future, "and on ones created later").on_hover_text("ALTER DEFAULT PRIVILEGES: applies to objects you create in this schema from now on");
        });
        let wide: Vec<&str> = self.wide_class.privileges().iter().filter(|x| self.wide_privs.contains(x)).copied().collect();
        let mut stmts = roles::grant_script(&for_role, &objects, &self.wanted);
        stmts.extend(roles::schema_wide_script(&for_role, &for_schema, self.wide_class, &wide, self.wide_future));
        if stmts.is_empty() {
            return None;
        }
        let script = script_text(&stmts);
        ui.add(egui::TextEdit::multiline(&mut script.as_str()).font(FontId::monospace(12.0)).desired_rows(3).desired_width(f32::INFINITY));
        ui.horizontal(|ui| {
            let ok = self.production_ok(ui, p);
            if ui.add_enabled(editable && ok, egui::Button::new(RichText::new("Execute").color(Color32::WHITE)).fill(p.accent)).clicked() {
                self.execute(ctx, stmts.clone(), format!("Privileges of {for_role} updated"));
            }
            if ui.button("Open in query console").clicked() {
                action = Some(RolesAction::Script(format!("Grants for {for_role}"), script.clone()));
            }
            if ui.button("Revert").clicked() {
                self.wanted.clear();
                self.wide_privs.clear();
            }
        });
        action
    }

    /// On a production connection, a ticked confirmation before Execute.
    fn production_ok(&mut self, ui: &mut egui::Ui, p: &Palette) -> bool {
        if !self.cfg.production {
            return true;
        }
        crate::theme::checkbox(ui, p, &mut self.confirm, RichText::new("Change this production database").color(p.danger));
        self.confirm
    }

    fn edit_window(&mut self, ctx: &egui::Context, p: &Palette) -> Option<RolesAction> {
        let e = self.edit.as_mut()?;
        let mut open = true;
        let mut close = false;
        let mut run: Option<(Vec<String>, String)> = None;
        let mut action = None;
        let others: Vec<String> = self.roles.iter().map(|r| r.name.clone()).filter(|n| Some(n) != e.old.as_ref().map(|o| &o.name)).collect();
        let title = if e.old.is_some() { "Edit role" } else { "New role" };
        egui::Window::new(RichText::new(title).font(bold(15.0))).id(egui::Id::new("role-edit")).open(&mut open).collapsible(false).resizable(false).fixed_size([480.0, 0.0]).anchor(egui::Align2::CENTER_CENTER, [0.0, -40.0]).show(ctx, |ui| {
            egui::Grid::new("role-edit-grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label("Name");
                crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut e.role.name), 320.0, crate::theme::FIELD_H);
                ui.end_row();
                ui.label("Password");
                crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut e.password).password(true).hint_text(if e.old.is_some() { "leave empty to keep it" } else { "optional" }), 320.0, crate::theme::FIELD_H);
                ui.end_row();
                ui.label("Attributes");
                ui.vertical(|ui| {
                    for (v, t) in [
                        (&mut e.role.login, "Can log in (a user)"),
                        (&mut e.role.inherit, "Inherits privileges of its roles"),
                        (&mut e.role.createdb, "Can create databases"),
                        (&mut e.role.createrole, "Can create roles"),
                        (&mut e.role.superuser, "Superuser"),
                        (&mut e.role.replication, "Replication"),
                        (&mut e.role.bypassrls, "Bypasses row-level security"),
                    ] {
                        crate::theme::checkbox(ui, p, v, t);
                    }
                });
                ui.end_row();
                ui.label("Connection limit");
                crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut e.limit).hint_text("-1 for none"), 80.0, crate::theme::FIELD_H);
                ui.end_row();
                ui.label("Valid until");
                let mut until = e.role.valid_until.clone().unwrap_or_default();
                if crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut until).hint_text("forever, or 2027-01-01"), 200.0, crate::theme::FIELD_H).changed() {
                    e.role.valid_until = Some(until.trim().to_string()).filter(|v| !v.is_empty());
                }
                ui.end_row();
                ui.label("Member of");
                egui::ScrollArea::vertical().id_salt("role-member-of").max_height(120.0).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for o in &others {
                            let mut on = e.role.member_of.contains(o);
                            if crate::theme::checkbox(ui, p, &mut on, o.as_str()).changed() {
                                if on {
                                    e.role.member_of.push(o.clone());
                                } else {
                                    e.role.member_of.retain(|x| x != o);
                                }
                            }
                        }
                    });
                });
                ui.end_row();
            });
            e.role.conn_limit = e.limit.trim().parse().unwrap_or(-1);
            let pw = Some(e.password.as_str()).filter(|p| !p.is_empty());
            let name_ok = !e.role.name.trim().is_empty();
            let stmts = roles::role_script(e.old.as_ref(), &e.role, pw);
            // the preview never shows the password
            let preview = script_text(&roles::role_script(e.old.as_ref(), &e.role, pw.map(|_| "********")));
            ui.add_space(6.0);
            ui.add(egui::TextEdit::multiline(&mut preview.as_str()).font(FontId::monospace(12.0)).desired_rows(3).desired_width(f32::INFINITY));
            if !name_ok {
                ui.label(RichText::new("Enter a name").color(p.warning));
            }
            let confirm_needed = self.cfg.production;
            ui.horizontal(|ui| {
                if confirm_needed {
                    crate::theme::checkbox(ui, p, &mut e.confirm, RichText::new("Change this production database").color(p.danger));
                }
                let ready = name_ok && !stmts.is_empty() && (!confirm_needed || e.confirm);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled(ready, egui::Button::new(RichText::new("Execute").color(Color32::WHITE)).fill(p.accent)).clicked() {
                        run = Some((stmts.clone(), format!("Role {} saved", e.role.name)));
                    }
                    if ui.add_enabled(name_ok && !stmts.is_empty(), egui::Button::new("Open in query console")).clicked() {
                        let mut text = script_text(&roles::role_script(e.old.as_ref(), &e.role, None));
                        if pw.is_some() {
                            text = format!("-- The password isn't copied here; set it with Execute in Users and roles\n{text}");
                        }
                        action = Some(RolesAction::Script(format!("Role {}", e.role.name), text));
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        });
        if let Some((stmts, what)) = run {
            let name = self.edit.as_ref().map(|e| e.role.name.clone());
            self.execute(ctx, stmts, what);
            self.selected = name;
            close = true;
        }
        if !open || close {
            self.edit = None;
        }
        action
    }

    fn drop_window(&mut self, ctx: &egui::Context, p: &Palette) -> Option<RolesAction> {
        let d = self.drop.as_mut()?;
        let mut open = true;
        let mut close = false;
        let mut run: Option<Vec<String>> = None;
        let mut action = None;
        let others: Vec<String> = self.roles.iter().map(|r| r.name.clone()).filter(|n| *n != d.name).collect();
        let production = self.cfg.production;
        egui::Window::new(RichText::new(format!("Drop role {}", d.name)).font(bold(15.0))).id(egui::Id::new("role-drop")).open(&mut open).collapsible(false).resizable(false).fixed_size([480.0, 0.0]).anchor(egui::Align2::CENTER_CENTER, [0.0, -40.0]).show(ctx, |ui| {
            ui.label("A role that owns objects or holds privileges can't be dropped until they're handed over or removed.");
            ui.horizontal(|ui| {
                crate::theme::checkbox(ui, p, &mut d.reassign, "First give its objects in this database to");
                egui::ComboBox::from_id_salt("role-drop-to").selected_text(if d.to.is_empty() { "pick a role" } else { &d.to }).show_ui(ui, |ui| {
                    for o in &others {
                        if ui.selectable_label(d.to == *o, o).clicked() {
                            d.to = o.clone();
                        }
                    }
                });
            });
            ui.label(RichText::new("That runs REASSIGN OWNED and DROP OWNED, which only reach this database: repeat them in every other database where the role owns objects.").size(11.5).color(p.faint));
            let to = (d.reassign && !d.to.is_empty()).then_some(d.to.as_str());
            let stmts = roles::drop_role_script(&d.name, to);
            ui.add(egui::TextEdit::multiline(&mut script_text(&stmts).as_str()).font(FontId::monospace(12.0)).desired_rows(3).desired_width(f32::INFINITY));
            if production {
                ui.label(RichText::new(format!("Type {} to drop it from this production database", d.name)).color(p.danger));
                crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut d.typed), 240.0, crate::theme::FIELD_H);
            }
            let ready = (!production || d.typed == d.name) && (!d.reassign || to.is_some());
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled(ready, egui::Button::new(RichText::new("Drop").color(Color32::WHITE)).fill(p.danger)).clicked() {
                        run = Some(stmts.clone());
                    }
                    if ui.button("Open in query console").clicked() {
                        action = Some(RolesAction::Script(format!("Drop role {}", d.name), script_text(&stmts)));
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        });
        if let Some(stmts) = run {
            let name = d.name.clone();
            self.execute(ctx, stmts, format!("Role {name} dropped"));
            close = true;
        }
        if !open || close {
            self.drop = None;
        }
        action
    }
}
