//! "Add from AWS": scan regions for RDS/Aurora databases, DynamoDB and
//! Athena with the user's AWS credentials, then add the ones ticked as
//! connections. An RDS instance can become several connections (one per
//! database, each with its own secret and user).

use crate::theme::{bold, Palette};
use databug_core::{ConnectionConfig, DbKind};
use databug_drivers::Found;
use eframe::egui::{self, Color32, RichText};
use std::sync::mpsc::{self, Receiver};

struct Row {
    found: Found,
    on: bool,
    name: String,
    database: String,
    secret: String,
    /// Already a connection with the same address (or region/workgroup).
    exists: bool,
}

pub struct AwsDiscovery {
    profile: String,
    regions: Vec<String>,
    rx: Option<Receiver<(Vec<Found>, Vec<String>)>>,
    rows: Vec<Row>,
    errors: Vec<String>,
    scanned: bool,
}

pub enum DiscoveryOutcome {
    Open,
    Close,
    Add(Vec<ConnectionConfig>),
}

fn default_name(f: &Found, database: &str) -> String {
    if database.is_empty() || matches!(f.kind, DbKind::DynamoDb | DbKind::Athena) {
        f.name.clone()
    } else {
        format!("{} · {database}", f.name)
    }
}

fn same(c: &ConnectionConfig, f: &Found, database: &str) -> bool {
    c.kind == f.kind
        && match f.kind {
            DbKind::DynamoDb => c.database == f.region,
            DbKind::Athena => c.region == f.region && c.workgroup == f.user,
            _ => c.host.eq_ignore_ascii_case(&f.host) && c.port == f.port && c.database == database,
        }
}

impl AwsDiscovery {
    pub fn new(region_hint: Option<String>) -> Self {
        AwsDiscovery { profile: String::new(), regions: vec![region_hint.unwrap_or_else(|| "us-east-1".into())], rx: None, rows: Vec::new(), errors: Vec::new(), scanned: false }
    }

    /// The connection each ticked row becomes.
    fn configs(&self) -> Vec<ConnectionConfig> {
        self.rows
            .iter()
            .filter(|r| r.on)
            .map(|r| {
                let f = &r.found;
                let mut c = ConnectionConfig::new(f.kind);
                // ids are time-based: keep them distinct when several are made at once
                c.id = format!("{}{}", c.id, self.rows.iter().position(|x| std::ptr::eq(x, r)).unwrap_or(0));
                c.name = if r.name.trim().is_empty() { default_name(f, &r.database) } else { r.name.trim().to_string() };
                match f.kind {
                    DbKind::DynamoDb => {
                        c.database = f.region.clone();
                        c.user = self.profile.trim().to_string();
                    }
                    DbKind::Athena => {
                        c.region = f.region.clone();
                        c.user = self.profile.trim().to_string();
                        c.workgroup = f.user.clone();
                    }
                    _ => {
                        c.host = f.host.clone();
                        c.port = f.port;
                        c.database = r.database.trim().to_string();
                        c.user = f.user.clone();
                        c.password_secret = r.secret.trim().to_string();
                        c.aws_profile = self.profile.trim().to_string();
                        c.region = f.region.clone();
                    }
                }
                c
            })
            .collect()
    }

    pub fn show(&mut self, ctx: &egui::Context, p: &Palette, rt: &tokio::runtime::Handle, existing: &[ConnectionConfig]) -> DiscoveryOutcome {
        if let Some((found, errors)) = self.rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.rx = None;
            self.scanned = true;
            self.errors = errors;
            self.rows = found
                .into_iter()
                .map(|f| {
                    let exists = existing.iter().any(|c| same(c, &f, &f.database));
                    Row { name: String::new(), database: f.database.clone(), secret: f.secret.clone(), on: !exists, exists, found: f }
                })
                .collect();
        }
        let mut outcome = DiscoveryOutcome::Open;
        let mut open = true;
        egui::Window::new(RichText::new("Add from AWS").font(bold(15.0)))
            .id(egui::Id::new("aws-discovery"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([860.0, 520.0])
            .anchor(egui::Align2::CENTER_CENTER, [0.0, -20.0])
            .show(ctx, |ui| {
                ui.label(RichText::new("Finds RDS and Aurora databases, DynamoDB and Athena with your AWS credentials (read-only calls; nothing in AWS changes).").size(12.0).color(p.muted));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("AWS profile");
                    crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut self.profile).hint_text("default"), 180.0, crate::theme::FIELD_H_COMPACT);
                    let scanning = self.rx.is_some();
                    if ui.add_enabled(!scanning && !self.regions.is_empty(), egui::Button::new(if self.scanned { "Scan again" } else { "Scan" })).clicked() {
                        let (tx, rx) = mpsc::channel();
                        let (profile, regions, ctx) = (self.profile.clone(), self.regions.clone(), ui.ctx().clone());
                        rt.spawn(async move {
                            let _ = tx.send(databug_drivers::discover(&profile, &regions).await);
                            ctx.request_repaint();
                        });
                        self.rx = Some(rx);
                    }
                    if scanning {
                        ui.spinner();
                        ui.label(RichText::new(format!("Scanning {} region(s)…", self.regions.len())).color(p.muted));
                    }
                });
                ui.collapsing(format!("Regions ({} chosen)", self.regions.len()), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for r in databug_drivers::REGIONS {
                            let mut on = self.regions.iter().any(|x| x == r);
                            if crate::theme::checkbox(ui, p, &mut on, *r).changed() {
                                if on {
                                    self.regions.push(r.to_string());
                                } else {
                                    self.regions.retain(|x| x != r);
                                }
                            }
                        }
                    });
                });
                for e in &self.errors {
                    ui.label(RichText::new(e).size(11.5).color(p.warning));
                }
                ui.separator();
                let mut split: Option<usize> = None;
                egui::ScrollArea::vertical().max_height(340.0).auto_shrink([false, true]).show(ui, |ui| {
                    if self.scanned && self.rows.is_empty() {
                        ui.label(RichText::new("Nothing found in these regions.").color(p.faint));
                    }
                    egui::Grid::new("aws-found").num_columns(6).spacing([10.0, 6.0]).striped(true).show(ui, |ui| {
                        if !self.rows.is_empty() {
                            for h in ["", "Found", "Database", "Secret (user and password)", "Connection name", ""] {
                                ui.label(RichText::new(h).size(11.5).color(p.muted));
                            }
                            ui.end_row();
                        }
                        for (i, r) in self.rows.iter_mut().enumerate() {
                            crate::theme::checkbox(ui, p, &mut r.on, "");
                            ui.vertical(|ui| {
                                ui.label(RichText::new(format!("{} · {}", r.found.kind.label(), r.found.name)).strong());
                                let addr = if r.found.host.is_empty() { r.found.region.clone() } else { format!("{}:{} · {}", r.found.host, r.found.port, r.found.region) };
                                ui.label(RichText::new(addr).size(11.0).color(p.faint));
                                let mut tags = vec![r.found.detail.clone()];
                                if !r.found.public && !r.found.host.is_empty() {
                                    tags.push("private: may need an SSH tunnel".into());
                                }
                                if r.exists {
                                    tags.push("already added".into());
                                }
                                ui.label(RichText::new(tags.join(" · ")).size(11.0).color(if r.exists { p.warning } else { p.faint }));
                            });
                            let rds = !matches!(r.found.kind, DbKind::DynamoDb | DbKind::Athena);
                            if rds {
                                crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut r.database).hint_text(r.found.kind.default_database()), 120.0, crate::theme::FIELD_H_COMPACT);
                                crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut r.secret).hint_text("name or ARN; empty: keychain password"), 230.0, crate::theme::FIELD_H_COMPACT)
                                    .on_hover_text("An AWS Secrets Manager secret with this database's user and password. Its layout is read automatically; edit the connection afterwards to check or map its fields.");
                            } else {
                                ui.label("");
                                ui.label(RichText::new("your AWS credentials").size(11.5).color(p.faint));
                            }
                            let hint = default_name(&r.found, &r.database);
                            crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut r.name).hint_text(hint), 180.0, crate::theme::FIELD_H_COMPACT);
                            if rds && ui.small_button("+ database").on_hover_text("Add another connection to this server, for another database or user").clicked() {
                                split = Some(i);
                            }
                            ui.end_row();
                        }
                    });
                });
                if let Some(i) = split {
                    let found = self.rows[i].found.clone();
                    self.rows.insert(i + 1, Row { found, on: true, name: String::new(), database: String::new(), secret: String::new(), exists: false });
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let n = self.rows.iter().filter(|r| r.on).count();
                    if ui.add_enabled(n > 0, egui::Button::new(RichText::new(format!("Add {n} connection{}", if n == 1 { "" } else { "s" })).color(Color32::WHITE)).fill(p.accent)).clicked() {
                        outcome = DiscoveryOutcome::Add(self.configs());
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = DiscoveryOutcome::Close;
                    }
                });
            });
        if !open {
            outcome = DiscoveryOutcome::Close;
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(kind: DbKind) -> Found {
        Found { kind, name: "orders-prod".into(), region: "us-east-1".into(), host: "orders.abc.rds.amazonaws.com".into(), port: 5432, database: "orders".into(), user: "admin".into(), secret: "arn:aws:secretsmanager:us-east-1:1:secret:rds!db-1".into(), public: false, detail: String::new() }
    }

    #[test]
    fn one_server_becomes_one_connection_per_database() {
        let mut d = AwsDiscovery::new(None);
        d.profile = "work".into();
        let f = found(DbKind::Postgres);
        d.rows.push(Row { found: f.clone(), on: true, name: String::new(), database: "billing".into(), secret: "billing/app".into(), exists: false });
        d.rows.push(Row { found: f, on: true, name: String::new(), database: "reporting".into(), secret: "reporting/ro".into(), exists: false });
        let c = d.configs();
        assert_eq!(c.len(), 2);
        assert_ne!(c[0].id, c[1].id);
        assert_eq!((c[0].name.as_str(), c[0].password_secret.as_str(), c[0].aws_profile.as_str()), ("orders-prod · billing", "billing/app", "work"));
        assert_eq!((c[1].database.as_str(), c[1].host.as_str(), c[1].port), ("reporting", "orders.abc.rds.amazonaws.com", 5432));
        assert!(same(&c[1], &d.rows[1].found, "reporting"));
    }

    #[test]
    fn aws_engines_use_the_profile() {
        let mut d = AwsDiscovery::new(None);
        d.profile = "work".into();
        let mut f = found(DbKind::Athena);
        f.user = "analytics".into();
        d.rows.push(Row { found: f, on: true, name: String::new(), database: String::new(), secret: String::new(), exists: false });
        let c = &d.configs()[0];
        assert_eq!((c.user.as_str(), c.workgroup.as_str(), c.region.as_str()), ("work", "analytics", "us-east-1"));
    }
}
