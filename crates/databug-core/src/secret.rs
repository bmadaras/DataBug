//! Reading sign-in details out of a secret whose layout isn't fixed: JSON at
//! any depth (including JSON stored inside a JSON string), a connection URL,
//! `key=value;` pairs, or a bare password. Fields are found by the user's
//! mapping (a dotted path per field) or else by their usual key names.

use serde_json::Value;
use std::collections::BTreeMap;

/// The fields a secret can supply.
pub const FIELDS: [&str; 5] = ["user", "password", "host", "port", "database"];

/// Key names each field is usually stored under, compared without case,
/// `_`, `-` or `.`.
fn aliases(field: &str) -> &'static [&'static str] {
    match field {
        "user" => &["username", "user", "userid", "uid", "login", "dbuser", "dbusername", "masterusername", "user name"],
        "password" => &["password", "pass", "passwd", "pwd", "dbpassword", "masterpassword", "masteruserpassword", "secret"],
        "host" => &["host", "hostname", "server", "endpoint", "address", "dbhost", "datasource", "proxyendpoint"],
        "port" => &["port", "dbport"],
        "database" => &["dbname", "database", "db", "databasename", "initialcatalog", "schema", "dbinstanceidentifier"],
        _ => &[],
    }
}

fn norm(k: &str) -> String {
    k.chars().filter(|c| !matches!(c, '_' | '-' | '.' | ' ')).flat_map(char::to_lowercase).collect()
}

/// What a secret supplied. Never logged or saved.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SecretLogin {
    pub user: Option<String>,
    pub password: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub database: Option<String>,
    /// Where each field was found (a dotted path, `url` or `text`), for the
    /// dialog to show instead of the values.
    pub found_at: BTreeMap<String, String>,
}

/// Every leaf's dotted path and scalar value; strings that hold JSON are
/// opened up, so `{"creds": "{\"pw\": \"x\"}"}` gives `creds.pw`.
fn leaves(v: &Value, prefix: &str, out: &mut Vec<(String, String)>) {
    let join = |k: &str| if prefix.is_empty() { k.to_string() } else { format!("{prefix}.{k}") };
    match v {
        Value::Object(m) => m.iter().for_each(|(k, v)| leaves(v, &join(k), out)),
        Value::Array(a) => a.iter().enumerate().for_each(|(i, v)| leaves(v, &join(&i.to_string()), out)),
        Value::String(s) => match serde_json::from_str::<Value>(s.trim()) {
            Ok(inner @ (Value::Object(_) | Value::Array(_))) => leaves(&inner, prefix, out),
            _ => out.push((prefix.to_string(), s.clone())),
        },
        Value::Number(n) => out.push((prefix.to_string(), n.to_string())),
        Value::Bool(b) => out.push((prefix.to_string(), b.to_string())),
        Value::Null => {}
    }
}

/// `scheme://user:pass@host:port/db?…`, percent-decoding user and password.
fn parse_url(s: &str) -> Option<BTreeMap<&'static str, String>> {
    let (_, rest) = s.trim().split_once("://")?;
    let rest = rest.split(['?', '#']).next()?;
    let (auth, hostpart) = rest.rsplit_once('@').map(|(a, h)| (Some(a), h)).unwrap_or((None, rest));
    let (hostport, db) = hostpart.split_once('/').map(|(h, d)| (h, Some(d))).unwrap_or((hostpart, None));
    let mut m = BTreeMap::new();
    if let Some(a) = auth {
        let (u, p) = a.split_once(':').map(|(u, p)| (u, Some(p))).unwrap_or((a, None));
        m.insert("user", decode(u));
        if let Some(p) = p {
            m.insert("password", decode(p));
        }
    }
    let (h, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h, Some(p)),
        _ => (hostport, None),
    };
    if !h.is_empty() {
        m.insert("host", h.trim_matches(['[', ']']).to_string());
    }
    if let Some(p) = port {
        m.insert("port", p.to_string());
    }
    if let Some(d) = db.filter(|d| !d.is_empty()) {
        m.insert("database", decode(d));
    }
    Some(m)
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The secret's leaf paths, sorted, for the dialog's mapping lists (no values).
pub fn paths(secret: &str) -> Vec<String> {
    let mut v = leaf_paths(secret);
    v.sort();
    v.dedup();
    v
}

fn leaf_paths(secret: &str) -> Vec<String> {
    match serde_json::from_str::<Value>(secret.trim()) {
        Ok(v @ (Value::Object(_) | Value::Array(_))) => {
            let mut out = Vec::new();
            leaves(&v, "", &mut out);
            out.into_iter().map(|(p, _)| p).collect()
        }
        _ => pairs(secret).map(|p| p.into_iter().map(|(k, _)| k).collect()).unwrap_or_default(),
    }
}

/// `Server=h;User Id=u;Password=p` or one `key=value` per line.
/// A piece without `=` belongs to the value before it (`Password=a;b`).
fn pairs(s: &str) -> Option<Vec<(String, String)>> {
    let mut v: Vec<(String, String)> = Vec::new();
    for x in s.split([';', '\n']) {
        match x.split_once('=') {
            Some((k, val)) if !k.trim().is_empty() => v.push((k.trim().to_string(), val.trim().to_string())),
            _ => match v.last_mut() {
                Some(last) if !x.is_empty() => {
                    last.1.push(';');
                    last.1.push_str(x);
                }
                _ if x.trim().is_empty() => {}
                _ => return None,
            },
        }
    }
    (v.len() >= 2).then_some(v)
}

/// Interpret a secret. `map` holds the user's chosen path per field; other
/// fields are found by key name, then from any connection URL inside it.
pub fn interpret(secret: &str, map: &BTreeMap<String, String>) -> SecretLogin {
    let leaves: Vec<(String, String)> = match serde_json::from_str::<Value>(secret.trim()) {
        Ok(v @ (Value::Object(_) | Value::Array(_))) => {
            let mut out = Vec::new();
            leaves(&v, "", &mut out);
            out
        }
        _ => pairs(secret).unwrap_or_default(),
    };
    let mut got: BTreeMap<&str, (String, String)> = BTreeMap::new();
    for f in FIELDS {
        let hit = match map.get(f).filter(|p| !p.is_empty()) {
            Some(path) => leaves.iter().find(|(p, _)| p == path),
            // the shallowest key with a usual name, in alias order
            None => aliases(f).iter().find_map(|a| leaves.iter().filter(|(p, _)| norm(p.rsplit('.').next().unwrap_or(p)) == norm(a)).min_by_key(|(p, _)| p.matches('.').count())),
        };
        if let Some((p, v)) = hit {
            got.insert(f, (v.clone(), p.clone()));
        }
    }
    // a connection URL anywhere (or the whole secret) fills what's missing
    let urls = leaves.iter().map(|(p, v)| (p.clone(), v.clone())).chain(std::iter::once(("url".to_string(), secret.trim().to_string())));
    for (path, v) in urls {
        if let Some(u) = v.contains("://").then(|| parse_url(&v)).flatten() {
            for (f, val) in u {
                got.entry(f).or_insert((val, path.clone()));
            }
        }
    }
    if leaves.is_empty() && got.is_empty() && !secret.trim().is_empty() {
        got.insert("password", (secret.trim().to_string(), "text".into()));
    }
    let take = |f: &str| got.get(f).map(|(v, _)| v.clone());
    SecretLogin {
        user: take("user"),
        password: take("password"),
        host: take("host"),
        port: take("port").and_then(|p| p.trim().parse().ok()),
        database: take("database"),
        found_at: got.iter().map(|(f, (_, p))| (f.to_string(), p.clone())).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none() -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    #[test]
    fn rds_layout() {
        let l = interpret(r#"{"username":"app","password":"p@ss","engine":"postgres","host":"db.x.rds.amazonaws.com","port":5432,"dbname":"store"}"#, &none());
        assert_eq!((l.user.as_deref(), l.password.as_deref(), l.host.as_deref(), l.port, l.database.as_deref()), (Some("app"), Some("p@ss"), Some("db.x.rds.amazonaws.com"), Some(5432), Some("store")));
    }

    /// Two layouts seen in practice (values made up): an RDS cluster secret
    /// with `dbClusterIdentifier`, and a bare DSN URL.
    #[test]
    fn cluster_secret_and_dsn_layouts() {
        let l = interpret(r#"{"dbClusterIdentifier":"dev-cluster","password":"Xy9","dbname":"app","engine":"postgres","port":5432,"host":"dev-cluster.cluster-abc.us-east-1.rds.amazonaws.com","username":"app_owner"}"#, &none());
        assert_eq!((l.user.as_deref(), l.password.as_deref(), l.port, l.database.as_deref()), (Some("app_owner"), Some("Xy9"), Some(5432), Some("app")));
        assert_eq!(l.found_at["database"], "dbname");
        let l = interpret("postgres://auth_admin:p%2Fq@r@dev-cluster.cluster-abc.us-east-1.rds.amazonaws.com:5432/auth?application_name=auth", &none());
        assert_eq!((l.user.as_deref(), l.password.as_deref(), l.port, l.database.as_deref()), (Some("auth_admin"), Some("p/q@r"), Some(5432), Some("auth")));
        assert_eq!(l.host.as_deref(), Some("dev-cluster.cluster-abc.us-east-1.rds.amazonaws.com"));
        assert_eq!(l.found_at["password"], "url");
    }

    #[test]
    fn nested_and_double_encoded() {
        let s = r#"{"service":"billing","db":"{\"primary\":{\"creds\":{\"login\":\"svc\",\"pwd\":\"x\"},\"endpoint\":\"h1\",\"port\":\"6543\"}}"}"#;
        let l = interpret(s, &none());
        assert_eq!((l.user.as_deref(), l.password.as_deref(), l.host.as_deref(), l.port), (Some("svc"), Some("x"), Some("h1"), Some(6543)));
        assert_eq!(l.found_at["password"], "db.primary.creds.pwd");
    }

    #[test]
    fn mapping_overrides_guessing() {
        let s = r#"{"a":{"u":"one","k":"two","password":"decoy"}}"#;
        let map = BTreeMap::from([("user".to_string(), "a.u".to_string()), ("password".to_string(), "a.k".to_string())]);
        let l = interpret(s, &map);
        assert_eq!((l.user.as_deref(), l.password.as_deref()), (Some("one"), Some("two")));
        assert_eq!(paths(s), ["a.k", "a.password", "a.u"]);
    }

    #[test]
    fn urls_pairs_and_plain_text() {
        let l = interpret(r#"{"url":"postgresql://svc:p%40ss@pg.internal:5433/app?sslmode=require"}"#, &none());
        assert_eq!((l.user.as_deref(), l.password.as_deref(), l.host.as_deref(), l.port, l.database.as_deref()), (Some("svc"), Some("p@ss"), Some("pg.internal"), Some(5433), Some("app")));
        let l = interpret("Server=sql1;User Id=sa;Password=a;b", &none());
        assert_eq!((l.user.as_deref(), l.host.as_deref(), l.password.as_deref()), (Some("sa"), Some("sql1"), Some("a;b")));
        let l = interpret("just-a-password", &none());
        assert_eq!(l.password.as_deref(), Some("just-a-password"));
        assert_eq!(l.found_at["password"], "text");
    }
}
