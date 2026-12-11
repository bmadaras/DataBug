//! AWS sign-in shared by DynamoDB and Athena: the standard credential chain
//! (named profile, SSO, environment, `~/.aws/credentials`, IAM role).
//! DataBug stores no AWS secrets.

use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_credential_types::provider::ProvideCredentials;

pub(crate) struct Aws {
    pub conf: SdkConfig,
    pub region: String,
    /// Whether the chain found credentials.
    pub has_creds: bool,
}

/// `profile` and `region` may be empty (the default profile, the profile's
/// region); `endpoint` replaces the service's address (DynamoDB Local).
pub(crate) async fn load(profile: &str, region: &str, endpoint: &str) -> anyhow::Result<Aws> {
    let mut loader = aws_config::defaults(BehaviorVersion::latest());
    if !profile.trim().is_empty() {
        loader = loader.profile_name(profile.trim());
    }
    if !region.trim().is_empty() {
        loader = loader.region(Region::new(region.trim().to_string()));
    } else if !endpoint.trim().is_empty() {
        loader = loader.region(Region::new("us-east-1"));
    }
    if !endpoint.trim().is_empty() {
        loader = loader.endpoint_url(endpoint.trim());
    }
    let conf = loader.load().await;
    let region = conf.region().map(|r| r.to_string()).ok_or_else(|| anyhow::anyhow!("Enter a region, or set one in the AWS profile"))?;
    let has_creds = match conf.credentials_provider() {
        Some(p) => p.provide_credentials().await.is_ok(),
        None => false,
    };
    Ok(Aws { conf, region, has_creds })
}

pub(crate) const NO_CREDENTIALS: &str = "No AWS credentials found. Add keys with `aws configure`, sign in with `aws sso login`, or name a profile";

#[cfg(feature = "aws")]
pub use secrets::*;

#[cfg(feature = "aws")]
mod secrets {
    use super::load;
    use aws_sdk_secretsmanager::error::ProvideErrorMetadata as _;
    use databug_core::DbKind;

    /// Regions "Add from AWS" offers.
    // shortcut: a fixed list of commercial regions; read them from EC2's DescribeRegions if opt-in regions are needed
    pub const REGIONS: &[&str] = &[
        "us-east-1", "us-east-2", "us-west-1", "us-west-2", "ca-central-1", "sa-east-1", "eu-west-1", "eu-west-2", "eu-west-3", "eu-central-1", "eu-central-2", "eu-north-1", "eu-south-1", "eu-south-2", "ap-south-1", "ap-south-2", "ap-southeast-1", "ap-southeast-2", "ap-southeast-3", "ap-southeast-4", "ap-northeast-1", "ap-northeast-2", "ap-northeast-3", "ap-east-1", "me-south-1", "me-central-1", "af-south-1", "il-central-1",
    ];

    fn msg<E: aws_sdk_secretsmanager::error::ProvideErrorMetadata + std::error::Error + 'static, R: std::fmt::Debug>(e: aws_sdk_secretsmanager::error::SdkError<E, R>) -> String {
        match (e.code(), e.message()) {
            (Some(c), Some(m)) => format!("{c}: {m}"),
            _ => aws_sdk_secretsmanager::error::DisplayErrorContext(e).to_string(),
        }
    }

    /// The region in a secret's ARN (`arn:aws:secretsmanager:REGION:…`).
    pub fn arn_region(id: &str) -> Option<&str> {
        id.strip_prefix("arn:").and_then(|r| r.split(':').nth(2)).filter(|r| !r.is_empty())
    }

    #[derive(Debug, Clone)]
    pub struct SecretEntry {
        pub name: String,
        pub arn: String,
        pub description: String,
    }

    async fn client(profile: &str, region: &str) -> anyhow::Result<aws_sdk_secretsmanager::Client> {
        let aws = load(profile, region, "").await?;
        if !aws.has_creds {
            anyhow::bail!(super::NO_CREDENTIALS);
        }
        Ok(aws_sdk_secretsmanager::Client::new(&aws.conf))
    }

    /// The secrets the profile can see in a region (names only, no values).
    pub async fn list_secrets(profile: &str, region: &str) -> anyhow::Result<Vec<SecretEntry>> {
        let c = client(profile, region).await?;
        let mut out = Vec::new();
        let mut pages = c.list_secrets().into_paginator().send();
        while let Some(p) = pages.next().await {
            let p = p.map_err(|e| anyhow::anyhow!(msg(e)))?;
            out.extend(p.secret_list().iter().map(|s| SecretEntry { name: s.name.clone().unwrap_or_default(), arn: s.arn.clone().unwrap_or_default(), description: s.description.clone().unwrap_or_default() }));
        }
        out.sort_by_cached_key(|s| s.name.to_lowercase());
        Ok(out)
    }

    /// A secret's text (or binary as UTF-8), for the connection to sign in
    /// with. Kept in memory only: never logged, saved or shown.
    pub async fn read_secret(profile: &str, region: &str, id: &str) -> anyhow::Result<String> {
        let region = arn_region(id).unwrap_or(region);
        let c = client(profile, region).await?;
        let v = c.get_secret_value().secret_id(id).send().await.map_err(|e| anyhow::anyhow!("Couldn't read secret {id}: {}", msg(e)))?;
        if let Some(s) = v.secret_string {
            return Ok(s);
        }
        v.secret_binary.map(|b| String::from_utf8_lossy(b.as_ref()).into_owned()).ok_or_else(|| anyhow::anyhow!("Secret {id} is empty"))
    }

    /// A database "Add from AWS" found.
    #[derive(Debug, Clone)]
    pub struct Found {
        pub kind: DbKind,
        /// The RDS instance or cluster, DynamoDB region or Athena workgroup.
        pub name: String,
        pub region: String,
        pub host: String,
        pub port: u16,
        pub database: String,
        /// Master user (RDS) or workgroup (Athena).
        pub user: String,
        /// The RDS-managed master user secret, if AWS manages it.
        pub secret: String,
        pub public: bool,
        pub detail: String,
    }

    fn rds_kind(engine: &str) -> Option<DbKind> {
        Some(match engine {
            "postgres" | "aurora-postgresql" => DbKind::Postgres,
            "mysql" | "mariadb" | "aurora" | "aurora-mysql" => DbKind::MySql,
            e if e.starts_with("sqlserver") => DbKind::MsSql,
            e if e.starts_with("oracle") => DbKind::Oracle,
            e if e.starts_with("db2") => DbKind::Db2,
            _ => return None,
        })
    }

    fn rds_msg<E: aws_sdk_rds::error::ProvideErrorMetadata + std::error::Error + 'static, R: std::fmt::Debug>(e: aws_sdk_rds::error::SdkError<E, R>) -> String {
        match (e.code(), e.message()) {
            (Some(c), Some(m)) => format!("{c}: {m}"),
            _ => aws_sdk_rds::error::DisplayErrorContext(e).to_string(),
        }
    }

    async fn scan_region(profile: String, region: String) -> (Vec<Found>, Vec<String>) {
        let (mut found, mut errors) = (Vec::new(), Vec::new());
        let aws = match load(&profile, &region, "").await {
            Ok(a) if a.has_creds => a,
            Ok(_) => return (found, vec![super::NO_CREDENTIALS.to_string()]),
            Err(e) => return (found, vec![format!("{region}: {e}")]),
        };
        let rds = aws_sdk_rds::Client::new(&aws.conf);
        let mut pages = rds.describe_db_clusters().into_paginator().send();
        while let Some(p) = pages.next().await {
            match p {
                Ok(p) => found.extend(p.db_clusters().iter().filter_map(|c| {
                    Some(Found {
                        kind: rds_kind(c.engine.as_deref()?)?,
                        name: c.db_cluster_identifier.clone().unwrap_or_default(),
                        region: region.clone(),
                        host: c.endpoint.clone()?,
                        port: c.port.unwrap_or(0) as u16,
                        database: c.database_name.clone().unwrap_or_default(),
                        user: c.master_username.clone().unwrap_or_default(),
                        secret: c.master_user_secret.as_ref().and_then(|s| s.secret_arn.clone()).unwrap_or_default(),
                        public: c.publicly_accessible.unwrap_or(false),
                        detail: format!("Aurora cluster · {}", c.engine.as_deref().unwrap_or("")),
                    })
                })),
                Err(e) => {
                    errors.push(format!("RDS clusters in {region}: {}", rds_msg(e)));
                    break;
                }
            }
        }
        let mut pages = rds.describe_db_instances().into_paginator().send();
        while let Some(p) = pages.next().await {
            match p {
                // Aurora instances are reached through their cluster's endpoint
                Ok(p) => found.extend(p.db_instances().iter().filter(|i| i.db_cluster_identifier.is_none()).filter_map(|i| {
                    let ep = i.endpoint.as_ref()?;
                    Some(Found {
                        kind: rds_kind(i.engine.as_deref()?)?,
                        name: i.db_instance_identifier.clone().unwrap_or_default(),
                        region: region.clone(),
                        host: ep.address.clone()?,
                        port: ep.port.unwrap_or(0) as u16,
                        database: i.db_name.clone().unwrap_or_default(),
                        user: i.master_username.clone().unwrap_or_default(),
                        secret: i.master_user_secret.as_ref().and_then(|s| s.secret_arn.clone()).unwrap_or_default(),
                        public: i.publicly_accessible.unwrap_or(false),
                        detail: format!("RDS · {} {}", i.engine.as_deref().unwrap_or(""), i.engine_version.as_deref().unwrap_or("")),
                    })
                })),
                Err(e) => {
                    errors.push(format!("RDS instances in {region}: {}", rds_msg(e)));
                    break;
                }
            }
        }
        let ddb = aws_sdk_dynamodb::Client::new(&aws.conf);
        match ddb.list_tables().limit(1).send().await {
            Ok(t) if !t.table_names().is_empty() => found.push(Found { kind: DbKind::DynamoDb, name: format!("DynamoDB {region}"), region: region.clone(), host: String::new(), port: 0, database: String::new(), user: String::new(), secret: String::new(), public: true, detail: "DynamoDB tables in this region".into() }),
            Ok(_) => {}
            Err(e) => errors.push(format!("DynamoDB in {region}: {}", aws_sdk_dynamodb::error::DisplayErrorContext(e))),
        }
        let athena = aws_sdk_athena::Client::new(&aws.conf);
        match athena.list_work_groups().send().await {
            Ok(w) => found.extend(w.work_groups().iter().filter(|g| g.state.as_ref().is_none_or(|s| s.as_str() == "ENABLED")).map(|g| {
                let wg = g.name.clone().unwrap_or_default();
                Found { kind: DbKind::Athena, name: format!("Athena {wg} ({region})"), region: region.clone(), host: String::new(), port: 0, database: String::new(), user: wg, secret: String::new(), public: true, detail: "Athena workgroup".into() }
            })),
            Err(e) => errors.push(format!("Athena in {region}: {}", aws_sdk_athena::error::DisplayErrorContext(e))),
        }
        (found, errors)
    }

    /// RDS/Aurora databases, DynamoDB regions with tables and Athena
    /// workgroups in `regions`. Read-only calls; errors (no permission for a
    /// service, a disabled region) are listed, not fatal.
    pub async fn discover(profile: &str, regions: &[String]) -> (Vec<Found>, Vec<String>) {
        use futures_util::StreamExt;
        let results: Vec<_> = futures_util::stream::iter(regions.iter().cloned()).map(|r| scan_region(profile.to_string(), r)).buffer_unordered(6).collect().await;
        let (mut found, mut errors) = (Vec::new(), Vec::new());
        for (f, e) in results {
            found.extend(f);
            errors.extend(e);
        }
        errors.dedup();
        found.sort_by(|a, b| a.region.cmp(&b.region).then(a.kind.label().cmp(b.kind.label())).then(a.name.cmp(&b.name)));
        (found, errors)
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn region_from_arn() {
            assert_eq!(super::arn_region("arn:aws:secretsmanager:eu-west-1:123456789012:secret:db/app-AbCdEf"), Some("eu-west-1"));
            assert_eq!(super::arn_region("db/app"), None);
        }
    }
}
