//! PostgreSQL users, roles and privileges: the queries that read them and the
//! statements that change them. Every name and value is quoted here; callers
//! never format user input into SQL.

use databug_core::Dialect;
use std::collections::BTreeMap;

const D: Dialect = Dialect::Postgres;

fn q(name: &str) -> String {
    D.quote_ident(name)
}

fn lit(value: &str) -> String {
    D.quote_literal(value)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Role {
    pub name: String,
    pub login: bool,
    pub superuser: bool,
    pub createdb: bool,
    pub createrole: bool,
    pub inherit: bool,
    pub replication: bool,
    pub bypassrls: bool,
    /// -1 is no limit.
    pub conn_limit: i32,
    /// `None` is forever.
    pub valid_until: Option<String>,
    pub member_of: Vec<String>,
}

impl Default for Role {
    fn default() -> Self {
        Role { name: String::new(), login: true, superuser: false, createdb: false, createrole: false, inherit: true, replication: false, bypassrls: false, conn_limit: -1, valid_until: None, member_of: Vec::new() }
    }
}

/// Every role with its attributes and the roles it's a member of.
pub const ROLES_SQL: &str = "SELECT r.rolname, r.rolcanlogin, r.rolsuper, r.rolcreatedb, r.rolcreaterole, r.rolinherit, r.rolreplication, r.rolbypassrls, r.rolconnlimit, r.rolvaliduntil::text, \
    coalesce((SELECT string_agg(g.rolname, ',' ORDER BY g.rolname) FROM pg_auth_members m JOIN pg_roles g ON g.oid = m.roleid WHERE m.member = r.oid), '') \
    FROM pg_roles r WHERE r.rolname !~ '^pg_' ORDER BY r.rolcanlogin DESC, r.rolname";

pub fn parse_roles(rows: &[Vec<Option<String>>]) -> Vec<Role> {
    let s = |r: &[Option<String>], i: usize| r.get(i).cloned().flatten().unwrap_or_default();
    let b = |r: &[Option<String>], i: usize| matches!(s(r, i).as_str(), "t" | "true" | "1");
    rows.iter()
        .map(|r| Role {
            name: s(r, 0),
            login: b(r, 1),
            superuser: b(r, 2),
            createdb: b(r, 3),
            createrole: b(r, 4),
            inherit: b(r, 5),
            replication: b(r, 6),
            bypassrls: b(r, 7),
            conn_limit: s(r, 8).parse().unwrap_or(-1),
            valid_until: r.get(9).cloned().flatten().filter(|v| !v.is_empty() && v != "infinity"),
            // role names can hold commas; splitting is only wrong for those, which the dialog shows as two
            member_of: s(r, 10).split(',').filter(|x| !x.is_empty()).map(str::to_string).collect(),
        })
        .collect()
}

fn flag(on: bool, yes: &str) -> String {
    if on { yes.to_string() } else { format!("NO{yes}") }
}

/// The attribute clauses that differ from `old` (all of them for a new role).
fn options(old: Option<&Role>, new: &Role, password: Option<&str>) -> Vec<String> {
    let mut o = Vec::new();
    let changed = |f: fn(&Role) -> bool| old.map(|r| f(r) != f(new)).unwrap_or(true);
    for (get, word) in [
        ((|r: &Role| r.login) as fn(&Role) -> bool, "LOGIN"),
        (|r: &Role| r.superuser, "SUPERUSER"),
        (|r: &Role| r.createdb, "CREATEDB"),
        (|r: &Role| r.createrole, "CREATEROLE"),
        (|r: &Role| r.inherit, "INHERIT"),
        (|r: &Role| r.replication, "REPLICATION"),
        (|r: &Role| r.bypassrls, "BYPASSRLS"),
    ] {
        if changed(get) {
            o.push(flag(get(new), word));
        }
    }
    if old.map(|r| r.conn_limit != new.conn_limit).unwrap_or(new.conn_limit != -1) {
        o.push(format!("CONNECTION LIMIT {}", new.conn_limit.max(-1)));
    }
    if old.map(|r| r.valid_until != new.valid_until).unwrap_or(new.valid_until.is_some()) {
        o.push(format!("VALID UNTIL {}", lit(new.valid_until.as_deref().unwrap_or("infinity"))));
    }
    if let Some(p) = password {
        o.push(format!("PASSWORD {}", lit(p)));
    }
    o
}

/// Statements that create `new` (`old` is `None`) or turn `old` into `new`.
/// `password`: `None` leaves it as it is.
pub fn role_script(old: Option<&Role>, new: &Role, password: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    let name = q(&new.name);
    match old {
        None => {
            let o = options(None, new, password);
            out.push(format!("CREATE ROLE {name} WITH {}", o.join(" ")));
        }
        Some(old) => {
            if old.name != new.name {
                out.push(format!("ALTER ROLE {} RENAME TO {name}", q(&old.name)));
            }
            let o = options(Some(old), new, password);
            if !o.is_empty() {
                out.push(format!("ALTER ROLE {name} WITH {}", o.join(" ")));
            }
        }
    }
    let had: &[String] = old.map(|r| r.member_of.as_slice()).unwrap_or(&[]);
    for g in new.member_of.iter().filter(|g| !had.contains(g)) {
        out.push(format!("GRANT {} TO {name}", q(g)));
    }
    for g in had.iter().filter(|g| !new.member_of.contains(g)) {
        out.push(format!("REVOKE {} FROM {name}", q(g)));
    }
    out
}

/// Drop a role. Objects it owns block the drop, so they can first be handed
/// to `reassign_to` and its remaining privileges dropped (both only in the
/// current database).
pub fn drop_role_script(name: &str, reassign_to: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(to) = reassign_to {
        out.push(format!("REASSIGN OWNED BY {} TO {}", q(name), q(to)));
        out.push(format!("DROP OWNED BY {}", q(name)));
    }
    out.push(format!("DROP ROLE {}", q(name)));
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObjClass {
    Database,
    Schema,
    Table,
    Sequence,
    Function,
}

impl ObjClass {
    pub fn privileges(self) -> &'static [&'static str] {
        match self {
            ObjClass::Database => &["CONNECT", "CREATE", "TEMPORARY"],
            ObjClass::Schema => &["USAGE", "CREATE"],
            ObjClass::Table => &["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER"],
            ObjClass::Sequence => &["USAGE", "SELECT", "UPDATE"],
            ObjClass::Function => &["EXECUTE"],
        }
    }

    pub fn keyword(self) -> &'static str {
        match self {
            ObjClass::Database => "DATABASE",
            ObjClass::Schema => "SCHEMA",
            ObjClass::Table => "TABLE",
            ObjClass::Sequence => "SEQUENCE",
            ObjClass::Function => "FUNCTION",
        }
    }

    fn parse(s: &str) -> Option<ObjClass> {
        Some(match s {
            "database" => ObjClass::Database,
            "schema" => ObjClass::Schema,
            "table" => ObjClass::Table,
            "sequence" => ObjClass::Sequence,
            "function" => ObjClass::Function,
            _ => return None,
        })
    }
}

/// One object and the privileges the role holds on it directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grantable {
    pub class: ObjClass,
    pub schema: String,
    pub name: String,
    /// Functions: the argument list, as the server prints it.
    pub args: String,
    pub held: Vec<String>,
}

impl Grantable {
    /// The object as written after `GRANT … ON <KEYWORD>`.
    pub fn target(&self) -> String {
        match self.class {
            ObjClass::Database | ObjClass::Schema => q(&self.name),
            // the argument list comes from pg_get_function_identity_arguments
            ObjClass::Function => format!("{}.{}({})", q(&self.schema), q(&self.name), self.args),
            _ => format!("{}.{}", q(&self.schema), q(&self.name)),
        }
    }
}

/// The role's own privileges (not inherited, not PUBLIC's) on the current
/// database, every schema, and the tables, views, sequences and functions of
/// `schema`. Owners hold their default privileges until they're revoked.
pub fn privileges_sql(role: &str, schema: &str) -> String {
    let r = format!("(SELECT oid FROM pg_roles WHERE rolname = {})", lit(role));
    let s = lit(schema);
    let held = |acl: &str| format!("coalesce((SELECT string_agg(a.privilege_type, ',') FROM aclexplode({acl}) a WHERE a.grantee = {r}), '')");
    [
        format!("SELECT 'database', '', datname, '', {} FROM pg_database WHERE datname = current_database()", held("coalesce(datacl, acldefault('d', datdba))")),
        format!("SELECT 'schema', '', nspname, '', {} FROM pg_namespace WHERE nspname !~ '^pg_' AND nspname <> 'information_schema'", held("coalesce(nspacl, acldefault('n', nspowner))")),
        format!(
            "SELECT CASE WHEN c.relkind = 'S' THEN 'sequence' ELSE 'table' END, n.nspname, c.relname, '', {} FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {s} AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S')",
            held("coalesce(c.relacl, acldefault(CASE WHEN c.relkind = 'S' THEN 's' ELSE 'r' END::\"char\", c.relowner))")
        ),
        format!(
            "SELECT 'function', n.nspname, p.proname, pg_get_function_identity_arguments(p.oid), {} FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = {s} AND p.prokind IN ('f', 'p')",
            held("coalesce(p.proacl, acldefault('f', p.proowner))")
        ),
    ]
    .join(" UNION ALL ")
        + " ORDER BY 1, 2, 3, 4"
}

pub fn parse_privileges(rows: &[Vec<Option<String>>]) -> Vec<Grantable> {
    let s = |r: &[Option<String>], i: usize| r.get(i).cloned().flatten().unwrap_or_default();
    let mut out: Vec<Grantable> = rows
        .iter()
        .filter_map(|r| {
            Some(Grantable { class: ObjClass::parse(&s(r, 0))?, schema: s(r, 1), name: s(r, 2), args: s(r, 3), held: s(r, 4).split(',').filter(|x| !x.is_empty()).map(str::to_string).collect() })
        })
        .collect();
    out.sort_by(|a, b| a.class.cmp(&b.class).then(a.name.cmp(&b.name)).then(a.args.cmp(&b.args)));
    out
}

/// GRANT and REVOKE statements that take each object from `held` to
/// `wanted` (both by object index into `objects`).
pub fn grant_script(role: &str, objects: &[Grantable], wanted: &BTreeMap<usize, Vec<String>>) -> Vec<String> {
    let mut out = Vec::new();
    for (i, want) in wanted {
        let Some(o) = objects.get(*i) else { continue };
        let ordered = |f: &dyn Fn(&str) -> bool| o.class.privileges().iter().filter(|p| f(p)).copied().collect::<Vec<_>>();
        let add = ordered(&|p| want.iter().any(|w| w == p) && !o.held.iter().any(|h| h == p));
        let remove = ordered(&|p| o.held.iter().any(|h| h == p) && !want.iter().any(|w| w == p));
        if !add.is_empty() {
            out.push(format!("GRANT {} ON {} {} TO {}", add.join(", "), o.class.keyword(), o.target(), q(role)));
        }
        if !remove.is_empty() {
            out.push(format!("REVOKE {} ON {} {} FROM {}", remove.join(", "), o.class.keyword(), o.target(), q(role)));
        }
    }
    out
}

/// Grant `privs` on every existing table (or sequence, function) of a
/// schema, and optionally on the ones created later by the current user.
pub fn schema_wide_script(role: &str, schema: &str, class: ObjClass, privs: &[&str], future: bool) -> Vec<String> {
    if privs.is_empty() {
        return Vec::new();
    }
    let plural = match class {
        ObjClass::Sequence => "SEQUENCES",
        ObjClass::Function => "FUNCTIONS",
        _ => "TABLES",
    };
    let p = privs.join(", ");
    let mut out = vec![format!("GRANT {p} ON ALL {plural} IN SCHEMA {} TO {}", q(schema), q(role))];
    if future {
        out.push(format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {} GRANT {p} ON {plural} TO {}", q(schema), q(role)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_role_quotes_names_and_passwords() {
        let r = Role { name: "App User".into(), member_of: vec!["readers".into()], conn_limit: 5, ..Default::default() };
        let s = role_script(None, &r, Some("it's"));
        assert_eq!(s, ["CREATE ROLE \"App User\" WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE INHERIT NOREPLICATION NOBYPASSRLS CONNECTION LIMIT 5 PASSWORD 'it''s'", "GRANT readers TO \"App User\""]);
    }

    #[test]
    fn alter_only_what_changed() {
        let old = Role { name: "app".into(), member_of: vec!["a".into(), "b".into()], ..Default::default() };
        let mut new = old.clone();
        assert!(role_script(Some(&old), &new, None).is_empty());
        new.name = "app2".into();
        new.createdb = true;
        new.valid_until = Some("2027-01-01".into());
        new.member_of = vec!["b".into(), "c".into()];
        assert_eq!(
            role_script(Some(&old), &new, None),
            ["ALTER ROLE app RENAME TO app2", "ALTER ROLE app2 WITH CREATEDB VALID UNTIL '2027-01-01'", "GRANT c TO app2", "REVOKE a FROM app2"]
        );
    }

    #[test]
    fn drop_with_reassign() {
        assert_eq!(drop_role_script("old\"one", Some("postgres")), ["REASSIGN OWNED BY \"old\"\"one\" TO postgres", "DROP OWNED BY \"old\"\"one\"", "DROP ROLE \"old\"\"one\""]);
        assert_eq!(drop_role_script("x", None), ["DROP ROLE x"]);
    }

    #[test]
    fn grants_and_revokes_follow_the_checkboxes() {
        let objs = parse_privileges(&[
            vec![Some("table".into()), Some("Sales".into()), Some("orders".into()), Some(String::new()), Some("SELECT,UPDATE".into())],
            vec![Some("function".into()), Some("public".into()), Some("total".into()), Some("integer, text".into()), Some(String::new())],
        ]);
        let wanted = BTreeMap::from([(0, vec!["SELECT".to_string(), "INSERT".to_string()]), (1, vec!["EXECUTE".to_string()])]);
        assert_eq!(
            grant_script("app", &objs, &wanted),
            ["GRANT INSERT ON TABLE \"Sales\".orders TO app", "REVOKE UPDATE ON TABLE \"Sales\".orders FROM app", "GRANT EXECUTE ON FUNCTION public.total(integer, text) TO app"]
        );
        assert_eq!(
            schema_wide_script("app", "public", ObjClass::Table, &["SELECT"], true),
            ["GRANT SELECT ON ALL TABLES IN SCHEMA public TO app", "ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO app"]
        );
    }

    #[test]
    fn privilege_query_quotes_its_inputs() {
        let s = privileges_sql("o'brien", "we'ird");
        assert!(s.contains("rolname = 'o''brien'") && s.contains("nspname = 'we''ird'"));
    }
}
