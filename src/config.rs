//! The infra repo: a root `automata.yml` and one folder per app under `apps/`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use schemars::JsonSchema;
use serde::de::value::MapAccessDeserializer;
use serde::de::{MapAccess, SeqAccess, Unexpected, Visitor};
use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value;
use sha2::{Digest, Sha256};

use crate::operations::{JOB_LIMIT, JobSpec};
use crate::sched;

/// Host settings supplied by the service environment.
pub struct Env {
    pub data: PathBuf,
    pub infra: String,
    pub github_token: Option<String>,
    pub port: u16,
    pub release_repo: String,
}

fn var(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

impl Env {
    pub fn load() -> Result<Env> {
        Ok(Env {
            data: var("DATA_DIR").unwrap_or_else(|| "/var/lib/automata".into()).into(),
            infra: var("INFRA_REPO").context("INFRA_REPO is required: owner/repo[#branch], or a local path")?,
            github_token: var("GITHUB_TOKEN"),
            port: var("PORT").map(|p| p.parse()).transpose().context("PORT")?.unwrap_or(8080),
            release_repo: var("RELEASE_REPO").unwrap_or_else(|| "bgwastu/automata".into()),
        })
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub dashboard: Dashboard,
    pub tunnel: String,
    pub backup: Option<BackupRepo>,
    /// When to look for new versions of followed images. `None` turns it off.
    pub image_check: Option<String>,
    /// When to delete unused images and build cache. `None` turns it off.
    pub cleanup: Option<String>,
    pub self_update: bool,
    /// Defaults to the only account the token can see.
    pub cloudflare_account: Option<String>,
    /// When to restore the newest backup of each app into a throwaway volume. `None` turns it off.
    pub test_restore: Option<String>,
    pub secrets: Secrets,
    pub apps: Vec<App>,
    /// Apps that could not be loaded, with the reason.
    pub invalid: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Dashboard {
    /// Automata's own hostname, routed through the tunnel. Without it the dashboard is local only.
    pub domain: Option<String>,
    pub auth: Auth,
}

/// What a dashboard request must carry. There is no implicit open mode: a missing lock fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    /// A token from the Cloudflare Access application that covers the dashboard domain.
    Access,
    /// A session from DASHBOARD_PASSWORD.
    Password,
    /// Anyone who can reach the dashboard.
    Open,
}

/// Service credentials from the root `env`.
#[derive(Clone, Default, PartialEq)]
pub struct Secrets {
    pub cloudflare_token: Option<String>,
    pub password: Option<String>,
    /// Where to send alerts.
    pub notify_url: Option<String>,
}

/// App inputs for Compose interpolation and retained releases.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Environment {
    pub plain: BTreeMap<String, String>,
    pub encrypted: BTreeMap<String, String>,
}

impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Environment").field("keys", &self.keys().collect::<Vec<_>>()).finish()
    }
}

impl Environment {
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.plain.keys().chain(self.encrypted.keys())
    }

    pub fn resolve(&self) -> Result<BTreeMap<String, String>> {
        let mut resolved = self.plain.clone();
        for (key, value) in &self.encrypted {
            let value = crate::secrets::read_encrypted(value, true)
                .with_context(|| format!("env.{key}"))?
                .context("secret was not decrypted")?;
            resolved.insert(key.clone(), value);
        }
        Ok(resolved)
    }
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secrets(..)")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BackupRepo {
    /// R2 bucket in the Cloudflare account, created on the first backup.
    pub bucket: String,
    /// Folder inside the bucket, empty or ending in `/`, so several hosts can share one bucket.
    pub prefix: String,
    pub schedule: String,
    pub keep: Keep,
}

#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Keep {
    pub daily: u32,
    pub weekly: u32,
    pub monthly: u32,
}

impl Default for Keep {
    fn default() -> Self {
        Keep { daily: 7, weekly: 4, monthly: 6 }
    }
}

#[derive(Debug, Clone)]
pub struct App {
    pub name: String,
    /// The app's folder inside the infra checkout.
    pub dir: PathBuf,
    pub source: Option<Source>,
    /// Run this image instead of a compose file or Dockerfile in the folder.
    pub image: Option<String>,
    /// Volumes for `image`, like `data:/app/data`.
    pub volumes: Vec<String>,
    /// Hostnames routed through the tunnel to the app. Automata keeps their DNS records.
    pub domains: Vec<Domain>,
    /// Proposed Access settings by hostname. These are independent of deployment history.
    pub access: BTreeMap<String, AccessSpec>,
    /// Hostnames with `access: false`, whose Access application Automata must stop managing.
    pub unmanaged: BTreeSet<String>,
    pub env: Environment,
    pub backup: Option<AppBackup>,
    /// `backup: false`, as opposed to nothing said about backups.
    pub backup_declined: bool,
    pub jobs: Vec<JobSpec>,
    /// Revision of everything that changes what runs. Jobs, backup and Access settings are left
    /// out, so changing them does not redeploy the app.
    pub hash: String,
    /// Hash of the app folder alone, to tell a change in files from one in settings.
    pub files: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Domain {
    pub host: String,
    pub port: u16,
    /// Defaults to the first service.
    pub service: Option<String>,
}

/// Desired Cloudflare Access rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccessSpec {
    /// Reusable Allow policy. Empty only in records written for the removed inline allowlists.
    #[serde(default, deserialize_with = "nullable_string")]
    pub policy_id: String,
    pub protect: Vec<String>,
    #[serde(default)]
    pub public_paths: Vec<String>,
    /// Existing dedicated Cloudflare Access application to adopt during sync.
    pub application_id: Option<String>,
}

fn nullable_string<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// The name a routed service answers to on the shared network: the app's name for the main
/// service, `<service>.<app>` for any service. The main service has both.
pub fn alias(app: &str, service: Option<&str>) -> String {
    match service {
        Some(s) => format!("{s}.{app}"),
        None => app.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Source {
    pub github: String,
    pub branch: String,
    /// Pin to this commit instead of following the branch.
    pub commit: Option<String>,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AppBackup {
    pub schedule: String,
    pub mode: BackupMode,
    pub hook: Option<BackupHook>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BackupHook {
    /// Compose service to run the command in.
    pub service: String,
    /// Shell command, such as a database dump into a backed up volume.
    pub command: String,
}

/// How to get a consistent copy of the volumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BackupMode {
    /// Freeze the app's containers while the volumes are copied. Safe for SQLite and most
    /// databases; requests wait until the copy finishes instead of failing.
    Pause,
    /// Run the hook (like a database dump into the volume), then copy while running.
    Hook,
    /// Copy while the app runs. Only for files that are never written mid-change.
    Live,
}

/// Settings for the server, in the root `automata.yml`.
#[derive(JsonSchema, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
#[schemars(title = "Automata root config")]
struct RawRoot {
    /// Key pair from `automata keygen`. With it, anyone can encrypt a value without the password.
    encryption_key: Option<RawKey>,
    /// Publish the dashboard: a hostname, or a hostname and sign-in method.
    dashboard: Option<RawDashboard>,
    /// Name of the Cloudflare Tunnel. Defaults to `automata`.
    tunnel: Option<String>,
    /// Back up to Cloudflare R2: a bucket name, or a bucket with options.
    backup: Option<RawRepo>,
    /// Cron schedule for new versions of images with a moving tag, such as `latest` or `main`, or
    /// `false`. Defaults to every minute.
    image_check: Option<RawSchedule>,
    /// Cron schedule for removing unused images and build cache, or `false`.
    cleanup: Option<RawSchedule>,
    /// Install new releases automatically. Defaults to `true`.
    self_update: Option<bool>,
    /// Needed only when the Cloudflare token can see several accounts.
    cloudflare_account: Option<String>,
    /// Names mapped to reusable Cloudflare Access Allow policy UUIDs.
    access_policies: BTreeMap<String, String>,
    /// Credentials, each encrypted with `automata encrypt`.
    env: RawRootEnv,
}

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKey {
    /// Starts with `age1`. Used by `automata encrypt`.
    public: String,
    /// The other half, encrypted with AUTOMATA_PASSWORD.
    private: String,
}

#[derive(JsonSchema, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawRootEnv {
    /// Cloudflare API token, for routes, Access and backups.
    #[serde(rename = "CLOUDFLARE_API_TOKEN")]
    cloudflare_token: Option<String>,
    /// Password for `dashboard.auth: password`.
    #[serde(rename = "DASHBOARD_PASSWORD")]
    dashboard_password: Option<String>,
    /// Webhook that receives alerts as JSON. Slack and Discord webhook URLs work.
    #[serde(rename = "NOTIFY_WEBHOOK_URL")]
    notify_url: Option<String>,
}

pub fn schema(kind: &str) -> Result<schemars::Schema> {
    let settings = schemars::generate::SchemaSettings::draft2020_12().for_deserialize();
    Ok(match kind {
        "root" => settings.into_generator().into_root_schema_for::<RawRoot>(),
        "app" => settings.into_generator().into_root_schema_for::<RawApp>(),
        _ => bail!("schema kind must be root or app"),
    })
}

/// A setting written as one value or as a mapping. Each form is visited in place, not read through
/// a `Value` first, so mistakes inside it keep their line numbers.
macro_rules! shorthand {
    ($name:ident, $expected:literal, $($kind:ident => $variant:ident),+) => {
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
                struct Form;
                impl<'de> Visitor<'de> for Form {
                    type Value = $name;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str($expected)
                    }
                    $(shorthand!(@$kind $name $variant);)+
                }
                deserializer.deserialize_any(Form)
            }
        }
    };
    (@text $name:ident $variant:ident) => {
        fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<$name, E> {
            Ok($name::$variant(value.into()))
        }
    };
    (@flag $name:ident $variant:ident) => {
        fn visit_bool<E: serde::de::Error>(self, value: bool) -> std::result::Result<$name, E> {
            Ok($name::$variant(value))
        }
    };
    (@off $name:ident $variant:ident) => {
        fn visit_bool<E: serde::de::Error>(self, value: bool) -> std::result::Result<$name, E> {
            if value { Err(E::invalid_value(Unexpected::Bool(true), &self)) } else { Ok($name::$variant(value)) }
        }
    };
    (@number $name:ident $variant:ident) => {
        fn visit_u64<E: serde::de::Error>(self, value: u64) -> std::result::Result<$name, E> {
            value
                .try_into()
                .map($name::$variant)
                .map_err(|_| E::invalid_value(Unexpected::Unsigned(value), &self))
        }
    };
    (@list $name:ident $variant:ident) => {
        fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> std::result::Result<$name, A::Error> {
            let mut list = Vec::new();
            while let Some(item) = items.next_element()? {
                list.push(item);
            }
            Ok($name::$variant(list))
        }
    };
    (@map $name:ident $variant:ident) => {
        fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<$name, A::Error> {
            Deserialize::deserialize(MapAccessDeserializer::new(map)).map($name::$variant)
        }
    };
}

#[derive(JsonSchema)]
#[schemars(untagged)]
enum RawDashboard {
    Domain(String),
    Full(RawDashboardFull),
}

shorthand!(RawDashboard, "a hostname, or a mapping with domain and auth", text => Domain, map => Full);

#[derive(JsonSchema, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawDashboardFull {
    domain: Option<String>,
    /// Defaults to `password` when DASHBOARD_PASSWORD is set, and `access` otherwise.
    auth: Option<Auth>,
}

#[derive(JsonSchema)]
#[schemars(untagged)]
enum RawSchedule {
    On(bool),
    Cron(String),
}

shorthand!(RawSchedule, "a cron expression, or false", flag => On, text => Cron);

impl RawSchedule {
    fn resolve(schedule: Option<Self>, default: &str, name: &'static str) -> Result<Option<String>> {
        let cron = match schedule {
            None | Some(Self::On(true)) => default.to_string(),
            Some(Self::On(false)) => return Ok(None),
            Some(Self::Cron(cron)) => cron,
        };
        sched::parse(&cron).context(name)?;
        Ok(Some(cron))
    }
}

#[derive(JsonSchema)]
#[schemars(untagged)]
enum RawRepo {
    Bucket(String),
    Full(RawRepoFull),
}

shorthand!(RawRepo, "a bucket name, or a mapping with bucket, prefix, schedule and keep", text => Bucket, map => Full);

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepoFull {
    bucket: String,
    /// Folder inside the bucket, so several servers can share one.
    prefix: Option<String>,
    /// Cron schedule in server time. Defaults to 03:00 daily.
    schedule: Option<String>,
    /// How many daily, weekly and monthly snapshots to keep.
    #[serde(default)]
    keep: Keep,
    /// Cron schedule for restoring each app's newest backup into a throwaway volume, or `false`.
    /// Defaults to 05:00 on Sundays.
    test_restore: Option<RawSchedule>,
}

/// One app, in `apps/<name>/automata.yml`. An empty file runs the folder's Compose file or
/// Dockerfile.
#[derive(JsonSchema, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
#[schemars(title = "Automata app config")]
struct RawApp {
    /// Deploy from another GitHub repo: `owner/repo`, `owner/repo#branch`, or a mapping.
    source: Option<RawSource>,
    /// Run this image, with no Compose file or Dockerfile.
    image: Option<String>,
    /// Volumes for `image`, like `data:/app/data`.
    volumes: Option<Vec<String>>,
    /// Hostnames to publish, each mapped to `port`, `service:port`, or a mapping with access.
    routes: RawRoutes,
    /// Variables for Compose. A value from `automata encrypt` is decrypted on the server.
    env: BTreeMap<String, RawEnv>,
    /// `true` to back up the app's volumes, or a mapping with options. `false` says that they need
    /// no backup.
    backup: Option<RawAppBackup>,
    /// Recurring jobs by name. Renaming a job starts a new history.
    #[serde(default)]
    jobs: BTreeMap<String, RawJob>,
}

/// A command that runs on a schedule, in the image of one of the app's services.
#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawJob {
    /// Compose service whose image runs the command. Needed only when the app has several.
    service: Option<String>,
    /// Five-field cron expression in server time.
    schedule: String,
    /// Text runs in `sh`. A list such as `["node", "task.js"]` runs without a shell.
    command: RawCommand,
    /// Like `90s`, `5m` or `1h`. Defaults to 5m, at most 1h.
    timeout: Option<RawTimeout>,
    /// Keep the job but stop scheduling it.
    #[serde(default)]
    paused: bool,
}

#[derive(JsonSchema)]
#[schemars(untagged)]
enum RawCommand {
    Shell(String),
    Exec(Vec<String>),
}

shorthand!(RawCommand, "a command as text, or a list of the program and its arguments", text => Shell, list => Exec);

#[derive(JsonSchema)]
#[schemars(untagged)]
enum RawTimeout {
    Seconds(u32),
    Text(String),
}

shorthand!(RawTimeout, "a duration like 90s, 5m or 1h", number => Seconds, text => Text);

impl RawTimeout {
    fn seconds(&self) -> Result<u32> {
        let text = match self {
            Self::Seconds(seconds) => return Ok(*seconds),
            Self::Text(text) => text.trim(),
        };
        let unit = match text.chars().last() {
            Some('s') => 1,
            Some('m') => 60,
            Some('h') => 3600,
            _ => 0,
        };
        let number = text.get(..text.len().saturating_sub(1)).and_then(|n| n.trim().parse::<u32>().ok());
        number
            .and_then(|n| n.checked_mul(unit))
            .filter(|_| unit != 0)
            .with_context(|| format!("timeout {text:?} must look like 90s, 5m or 1h"))
    }
}

impl RawJob {
    fn resolve(self, name: String) -> Result<JobSpec> {
        let command = match self.command {
            RawCommand::Shell(text) => {
                anyhow::ensure!(!text.trim().is_empty(), "command is empty");
                vec!["sh".into(), "-c".into(), text]
            }
            RawCommand::Exec(list) => list,
        };
        let mut spec = JobSpec {
            name,
            service: self.service.unwrap_or_default(),
            schedule: self.schedule,
            command,
            timeout_seconds: self.timeout.map_or(Ok(DEFAULT_TIMEOUT), |timeout| timeout.seconds())?,
            paused: self.paused,
        };
        spec.validate()?;
        Ok(spec)
    }
}

/// A variable, as the text the app receives.
#[derive(JsonSchema)]
#[schemars(untagged)]
#[allow(dead_code, reason = "the variants only describe the schema")]
enum RawEnvForms {
    String(String),
    Bool(bool),
    Number(f64),
}

#[derive(JsonSchema)]
struct RawEnv(#[schemars(with = "RawEnvForms")] String);

impl<'de> Deserialize<'de> for RawEnv {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Form;
        impl Visitor<'_> for Form {
            type Value = RawEnv;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("text, a number, or true or false")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<RawEnv, E> {
                Ok(RawEnv(value.into()))
            }
            fn visit_bool<E: serde::de::Error>(self, value: bool) -> std::result::Result<RawEnv, E> {
                Ok(RawEnv(value.to_string()))
            }
            fn visit_u64<E: serde::de::Error>(self, value: u64) -> std::result::Result<RawEnv, E> {
                Ok(RawEnv(value.to_string()))
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> std::result::Result<RawEnv, E> {
                Ok(RawEnv(value.to_string()))
            }
            fn visit_f64<E: serde::de::Error>(self, value: f64) -> std::result::Result<RawEnv, E> {
                Ok(RawEnv(serde_yaml_ng::Number::from(value).to_string()))
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<RawEnv, E> {
                Err(E::custom("the variable has no value; write \"\" for an empty one"))
            }
        }
        deserializer.deserialize_any(Form)
    }
}

/// Kept in file order.
#[derive(JsonSchema, Default)]
struct RawRoutes(#[schemars(with = "BTreeMap<String, RawTarget>")] Vec<(String, RawTarget)>);

impl<'de> Deserialize<'de> for RawRoutes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Form;
        impl<'de> Visitor<'de> for Form {
            type Value = RawRoutes;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("hostnames, each mapped to a port or service:port, like `app.example.com: web:80`")
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<RawRoutes, E> {
                Ok(RawRoutes::default())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<RawRoutes, A::Error> {
                let mut routes = Vec::new();
                while let Some(route) = map.next_entry()? {
                    routes.push(route);
                }
                Ok(RawRoutes(routes))
            }
        }
        deserializer.deserialize_any(Form)
    }
}

/// `3000`, `service:3000`, or a mapping with `to` and `access`.
#[derive(JsonSchema)]
#[schemars(untagged)]
enum RawTarget {
    Port(u16),
    Service(String),
    Full(RawTargetFull),
}

shorthand!(RawTarget, "a port, service:port, or a mapping with to and access",
    number => Port, text => Service, map => Full);

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTargetFull {
    /// `port` or `service:port`.
    to: RawTo,
    /// Protect the hostname with Cloudflare Access, or `false` to stop managing its Access application.
    access: Option<RawAccess>,
}

#[derive(JsonSchema)]
#[schemars(untagged)]
enum RawTo {
    Port(u16),
    Service(String),
}

shorthand!(RawTo, "a port or service:port", number => Port, text => Service);

/// A policy name protects the whole hostname.
#[derive(JsonSchema)]
#[schemars(untagged)]
enum RawAccess {
    /// `false`. Automata stops managing the application, which stays in Cloudflare.
    Off(#[allow(dead_code, reason = "only false is accepted")] bool),
    Policy(String),
    Full(RawAccessSpec),
}

shorthand!(RawAccess, "a policy name, a mapping with policy, protect and public, or false",
    off => Off, text => Policy, map => Full);

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAccessSpec {
    /// Name of a reusable policy from the root `access_policies`.
    policy: String,
    /// Paths that need sign-in. Defaults to `/`, the whole hostname.
    #[serde(default)]
    protect: Option<Vec<String>>,
    /// Paths inside them that stay public. `/api/**` is `/api` and everything under it.
    #[serde(default)]
    public: Vec<String>,
    /// Existing Cloudflare Access application to adopt.
    application_id: Option<String>,
}

impl RawAccess {
    /// The rules, or `None` for `false`.
    fn resolve(self, policies: &BTreeMap<String, String>) -> Result<Option<AccessSpec>> {
        let spec = match self {
            Self::Off(_) => return Ok(None),
            Self::Policy(policy) => RawAccessSpec { policy, protect: None, public: Vec::new(), application_id: None },
            Self::Full(spec) => spec,
        };
        let id = policies
            .get(&spec.policy)
            .with_context(|| format!("access_policies in the root automata.yml has no {:?}", spec.policy))?;
        let public_paths = spec
            .public
            .into_iter()
            .flat_map(|path| match path.strip_suffix("/**") {
                Some(base) => vec![base.to_string(), format!("{base}/*")],
                None => vec![path],
            })
            .collect();
        let mut policy = AccessSpec {
            policy_id: id.to_ascii_lowercase(),
            protect: spec.protect.unwrap_or_else(|| vec!["/".into()]),
            public_paths,
            application_id: spec.application_id,
        };
        validate_access(&mut policy)?;
        Ok(Some(policy))
    }
}

#[derive(JsonSchema)]
#[schemars(untagged)]
enum RawSource {
    Repo(String),
    Full(RawSourceFull),
}

shorthand!(RawSource, "owner/repo, owner/repo#branch, or a mapping with github", text => Repo, map => Full);

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSourceFull {
    /// `owner/repo`.
    github: String,
    /// Defaults to `main`.
    branch: Option<String>,
    /// Pin to a full commit sha.
    commit: Option<String>,
    /// Folder of the app inside the repo.
    path: Option<String>,
}

#[derive(JsonSchema)]
#[schemars(untagged)]
enum RawAppBackup {
    On(bool),
    Full(RawBackupOptions),
}

shorthand!(RawAppBackup, "true, false, or a mapping with schedule, mode and hook", flag => On, map => Full);

#[derive(JsonSchema, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawBackupOptions {
    /// Cron schedule in server time.
    schedule: Option<String>,
    /// Defaults to `hook` when there is a hook, and `pause` otherwise.
    mode: Option<BackupMode>,
    /// A command to run first, such as a database dump.
    hook: Option<BackupHook>,
}

const DEFAULT_BACKUP: &str = "0 3 * * *";
const DEFAULT_IMAGE_CHECK: &str = "* * * * *";
const DEFAULT_CLEANUP: &str = "0 4 * * 0";
const DEFAULT_TEST_RESTORE: &str = "0 5 * * 0";
const DEFAULT_TIMEOUT: u32 = 300;
pub const COMPOSE_FILES: [&str; 4] = ["compose.yaml", "compose.yml", "docker-compose.yaml", "docker-compose.yml"];

pub fn load(root: &Path) -> Result<Config> {
    load_with(root, true)
}

/// Read a config for `automata check`, decrypting secrets only when asked to.
pub fn load_checked(root: &Path, require_secrets: bool) -> Result<Config> {
    let config = load_with(root, require_secrets)?;
    if require_secrets
        && config.secrets.cloudflare_token.is_none()
        && (config.dashboard.domain.is_some()
            || config.backup.is_some()
            || config.apps.iter().any(|app| !app.domains.is_empty()))
    {
        bail!("set env.CLOUDFLARE_API_TOKEN in the root automata.yml to use Cloudflare routing or backups");
    }
    Ok(config)
}

fn load_with(root: &Path, decrypt: bool) -> Result<Config> {
    let metadata = std::fs::metadata(root).with_context(|| format!("reading infra directory {}", root.display()))?;
    anyhow::ensure!(metadata.is_dir(), "{} is not an infra directory", root.display());
    // A missing root file means a wrong repo, branch or folder. Reading it as "no apps" would
    // stop everything that is running.
    let raw: RawRoot = yaml(&root.join("automata.yml"))?
        .context("automata.yml is missing or empty, so this is not an Automata infra directory")?;
    for (name, id) in &raw.access_policies {
        anyhow::ensure!(access_uuid(id), "access_policies.{name} must be a Cloudflare Access policy UUID");
    }
    if let Some(key) = &raw.encryption_key {
        crate::secrets::unlock(key.public.trim(), &key.private, decrypt)?;
    }
    let mut secrets = Secrets::default();
    let password_declared = raw.env.dashboard_password.is_some();
    for (key, declared, destination) in [
        ("CLOUDFLARE_API_TOKEN", raw.env.cloudflare_token, &mut secrets.cloudflare_token),
        ("DASHBOARD_PASSWORD", raw.env.dashboard_password, &mut secrets.password),
        ("NOTIFY_WEBHOOK_URL", raw.env.notify_url, &mut secrets.notify_url),
    ] {
        if let Some(value) = declared {
            *destination = crate::secrets::read_encrypted(&value, decrypt).with_context(|| format!("env.{key}"))?;
            anyhow::ensure!(destination.as_deref() != Some(""), "env.{key} must not be empty");
        }
    }
    if let Some(url) = &secrets.notify_url {
        anyhow::ensure!(
            url.trim().starts_with("https://") || url.trim().starts_with("http://"),
            "env.NOTIFY_WEBHOOK_URL must be an http or https URL"
        );
    }
    let image_check = RawSchedule::resolve(raw.image_check, DEFAULT_IMAGE_CHECK, "image_check")?;
    let cleanup = RawSchedule::resolve(raw.cleanup, DEFAULT_CLEANUP, "cleanup")?;
    let mut test_restore = None;
    let backup = raw
        .backup
        .map(|b| -> Result<_> {
            let b = match b {
                RawRepo::Bucket(bucket) => {
                    RawRepoFull { bucket, prefix: None, schedule: None, keep: Keep::default(), test_restore: None }
                }
                RawRepo::Full(full) => full,
            };
            let schedule = b.schedule.unwrap_or_else(|| DEFAULT_BACKUP.into());
            sched::parse(&schedule).context("backup.schedule")?;
            let n = &b.bucket;
            if n.len() < 3
                || n.len() > 63
                || !n.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            {
                bail!("backup.bucket must be 3 to 63 lowercase letters, digits and dashes");
            }
            if b.keep.daily == 0 {
                bail!("backup.keep.daily must be at least 1");
            }
            test_restore = RawSchedule::resolve(b.test_restore, DEFAULT_TEST_RESTORE, "backup.test_restore")?;
            Ok(BackupRepo { bucket: b.bucket, prefix: prefix(b.prefix.as_deref())?, schedule, keep: b.keep })
        })
        .transpose()?;

    let dash = match raw.dashboard {
        None => RawDashboardFull::default(),
        Some(RawDashboard::Domain(domain)) => RawDashboardFull { domain: Some(domain), auth: None },
        Some(RawDashboard::Full(full)) => full,
    };
    if let Some(d) = &dash.domain {
        check_host(d, false).context("dashboard.domain")?;
    }
    let auth = dash.auth.unwrap_or(if password_declared { Auth::Password } else { Auth::Access });
    if auth == Auth::Password && decrypt && secrets.password.is_none() {
        bail!("dashboard.auth is password, so set env.DASHBOARD_PASSWORD in the root automata.yml");
    }

    let mut config = Config {
        dashboard: Dashboard { domain: dash.domain, auth },
        tunnel: raw.tunnel.unwrap_or_else(|| "automata".into()),
        backup,
        image_check,
        cleanup,
        self_update: raw.self_update.unwrap_or(true),
        cloudflare_account: raw.cloudflare_account,
        test_restore,
        secrets,
        apps: vec![],
        invalid: BTreeMap::new(),
    };

    let mut names = Vec::new();
    let apps = root.join("apps");
    // Git keeps no empty folders, so removing the last app removes apps/ too.
    match std::fs::read_dir(&apps) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.with_context(|| format!("reading {}", apps.display()))?;
                if entry.file_type().with_context(|| format!("reading {}", entry.path().display()))?.is_dir() {
                    names.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("reading {}", apps.display())),
    }
    names.sort();

    let mut owners: HashMap<String, String> = HashMap::new();
    for d in config.dashboard.domain.iter() {
        owners.insert(d.clone(), "the dashboard".into());
    }
    for name in names {
        let app =
            load_app(&root.join("apps").join(&name), &name, &config, decrypt, &raw.access_policies).and_then(|app| {
                for d in &app.domains {
                    if let Some(owner) = owners.get(&d.host) {
                        bail!("{} is also used by {owner}", d.host);
                    }
                }
                Ok(app)
            });
        match app {
            Ok(app) => {
                for d in &app.domains {
                    owners.insert(d.host.clone(), app.name.clone());
                }
                config.apps.push(app);
            }
            Err(e) => {
                config.invalid.insert(name, format!("{e:#}"));
            }
        }
    }
    Ok(config)
}

fn prefix(p: Option<&str>) -> Result<String> {
    let p = p.unwrap_or("").trim_matches('/');
    if p.is_empty() {
        return Ok(String::new());
    }
    let ok = p.split('/').all(|s| {
        !s.is_empty() && s != "." && s != ".." && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    });
    if !ok {
        bail!("backup.prefix must look like apollo or hosts/apollo");
    }
    Ok(format!("{p}/"))
}

fn load_app(
    dir: &Path,
    name: &str,
    config: &Config,
    decrypt: bool,
    access_policies: &BTreeMap<String, String>,
) -> Result<App> {
    let valid = !name.is_empty()
        && name.len() <= 63
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-');
    if !valid {
        bail!("name must be lowercase letters, digits and dashes");
    }
    if name == "automata" {
        bail!("the name automata is reserved");
    }
    let raw: RawApp = yaml(&dir.join("automata.yml"))?.unwrap_or_default();
    // Every mistake is reported at once, one per line.
    let mut mistakes = Vec::new();
    let backup_declined = matches!(raw.backup, Some(RawAppBackup::On(false)));
    let options = match raw.backup {
        None | Some(RawAppBackup::On(false)) => None,
        Some(RawAppBackup::On(true)) => Some(RawBackupOptions::default()),
        Some(RawAppBackup::Full(options)) => Some(options),
    };
    let backup = options.and_then(|options| keep(&mut mistakes, app_backup(options, config)));
    let source = raw.source.and_then(|source| keep(&mut mistakes, app_source(source)));
    if let Some(image) = &raw.image {
        if image.trim().is_empty() || image.contains(char::is_whitespace) {
            mistakes.push("image must be an image reference like ghcr.io/you/app:latest".into());
        }
        if source.is_some() {
            mistakes.push("use either image or source, not both".into());
        }
        if let Some(f) = COMPOSE_FILES.iter().chain(&["Dockerfile"]).find(|f| dir.join(f).exists()) {
            mistakes.push(format!("image is set, so remove {f} or drop image"));
        }
    }
    let volumes = raw.volumes.unwrap_or_default();
    if !volumes.is_empty() && raw.image.is_none() {
        mistakes.push("volumes only applies with image; put them in the compose file".into());
    }
    for v in &volumes {
        let mut parts = v.split(':');
        let valid = match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(from), Some(to), mode, None) => {
                !from.is_empty() && to.starts_with('/') && matches!(mode, None | Some("ro" | "rw"))
            }
            _ => false,
        };
        if !valid {
            mistakes.push(format!("volumes: {v:?} must look like name:/path/in/container"));
        }
    }
    // Automata names the one service it generates for an image or a lone Dockerfile `app`.
    let generated = raw.image.is_some()
        || (source.is_none() && !COMPOSE_FILES.iter().any(|f| dir.join(f).exists()) && dir.join("Dockerfile").exists());
    let mut domains: Vec<Domain> = vec![];
    let mut access = BTreeMap::new();
    let mut unmanaged = BTreeSet::new();
    for (host, target) in raw.routes.0 {
        let route = (|| {
            let (to, policy) = match target {
                RawTarget::Port(port) => (RawTo::Port(port), None),
                RawTarget::Service(text) => (RawTo::Service(text), None),
                RawTarget::Full(full) => (full.to, full.access),
            };
            let (service, port) = match to {
                RawTo::Port(port) => (None, port),
                RawTo::Service(text) => parse_target(&text)?,
            };
            anyhow::ensure!(port != 0, "needs a nonzero port");
            anyhow::ensure!(service.as_deref().is_none_or(|s| !s.trim().is_empty()), "needs a service");
            check_host(&host, true)?;
            match policy.map(|policy| policy.resolve(access_policies)).transpose().context("access")? {
                Some(Some(spec)) => {
                    check_host(&host, false).context("Access requires an exact hostname")?;
                    access.insert(host.clone(), spec);
                }
                Some(None) => {
                    unmanaged.insert(host.clone());
                }
                None => {}
            }
            let service = service.or_else(|| generated.then(|| "app".into()));
            Ok(Domain { host: host.clone(), port, service })
        })();
        domains.extend(keep(&mut mistakes, route.with_context(|| format!("route {host}"))));
    }
    let mut plain = BTreeMap::new();
    let mut encrypted = BTreeMap::new();
    for (key, RawEnv(value)) in raw.env {
        let checked = (|| {
            anyhow::ensure!(crate::secrets::valid_name(&key), "is not a valid variable name");
            anyhow::ensure!(!value.contains('\0'), "contains a NUL byte");
            if crate::secrets::is_encrypted(&value) {
                crate::secrets::read_encrypted(&value, decrypt)?;
                return Ok(true);
            }
            Ok(false)
        })();
        match keep(&mut mistakes, checked.with_context(|| format!("env.{key}"))) {
            Some(true) => encrypted.insert(key, value),
            _ => plain.insert(key, value),
        };
    }
    if raw.jobs.len() > JOB_LIMIT {
        mistakes.push(format!("an app can define at most {JOB_LIMIT} jobs"));
    }
    let mut jobs = Vec::new();
    for (name, job) in raw.jobs {
        let mut job = job.resolve(name.clone()).with_context(|| format!("jobs.{name}"));
        if let Ok(job) = &mut job
            && job.service.is_empty()
            && generated
        {
            job.service = "app".into();
        }
        jobs.extend(keep(&mut mistakes, job));
    }
    if !mistakes.is_empty() {
        bail!("{}", mistakes.join("\n"));
    }
    let env = Environment { plain, encrypted };

    let mut hash = hash_dir(dir)?;
    let files = hex::encode(hash.clone().finalize());
    let deployed = serde_json::json!({
        "source": source, "image": raw.image, "volumes": volumes, "routes": domains, "env": env,
    });
    hash.update(b"automata-deploy-2");
    hash.update(serde_json::to_vec(&deployed)?);
    Ok(App {
        name: name.into(),
        dir: dir.into(),
        source,
        image: raw.image,
        volumes,
        domains,
        access,
        unmanaged,
        env,
        backup,
        backup_declined,
        jobs,
        hash: hex::encode(hash.finalize()),
        files,
    })
}

/// The value, or nothing after noting what is wrong with it.
fn keep<T>(mistakes: &mut Vec<String>, result: Result<T>) -> Option<T> {
    result.map_err(|error| mistakes.push(format!("{error:#}"))).ok()
}

fn app_source(source: RawSource) -> Result<Source> {
    let source = match source {
        RawSource::Full(full) => full,
        RawSource::Repo(repo) => {
            let (github, branch) = match repo.split_once('#') {
                Some((github, branch)) => (github.to_string(), Some(branch.to_string())),
                None => (repo, None),
            };
            RawSourceFull { github, branch, commit: None, path: None }
        }
    };
    let valid = source.github.split('/').count() == 2 && source.github.split('/').all(|part| !part.is_empty());
    anyhow::ensure!(valid, "source must name a repo like owner/repo, not {:?}", source.github);
    if let Some(commit) = &source.commit {
        let full = commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit());
        anyhow::ensure!(full, "source.commit must be a full 40-character sha");
    }
    Ok(Source {
        github: source.github,
        branch: source.branch.unwrap_or_else(|| "main".into()),
        commit: source.commit,
        path: source.path.unwrap_or_else(|| ".".into()),
    })
}

fn app_backup(options: RawBackupOptions, config: &Config) -> Result<AppBackup> {
    let repo = config.backup.as_ref().context("backup is on, but the root automata.yml has no backup bucket")?;
    if let Some(hook) = &options.hook {
        anyhow::ensure!(
            !hook.service.trim().is_empty() && !hook.command.trim().is_empty(),
            "backup.hook needs a service and command"
        );
    }
    let mode = options.mode.unwrap_or(if options.hook.is_some() { BackupMode::Hook } else { BackupMode::Pause });
    match (mode, &options.hook) {
        (BackupMode::Hook, None) => bail!("backup.mode hook needs backup.hook"),
        (BackupMode::Pause | BackupMode::Live, Some(_)) => bail!("backup.hook requires backup.mode: hook"),
        _ => {}
    }
    let schedule = options.schedule.unwrap_or_else(|| repo.schedule.clone());
    sched::parse(&schedule).context("backup.schedule")?;
    Ok(AppBackup { schedule, mode, hook: options.hook })
}

pub fn access_uuid(id: &str) -> bool {
    id.len() == 36
        && id
            .bytes()
            .enumerate()
            .all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
}

fn validate_access(policy: &mut AccessSpec) -> Result<()> {
    if policy.application_id.as_deref().is_some_and(|id| !access_uuid(id)) {
        bail!("application_id must be a Cloudflare Access application UUID");
    }
    let valid_path = |path: &str| {
        path == "/"
            || (path.len() <= 512
                && path.strip_prefix('/').is_some_and(|tail| {
                    tail.split('/').all(|part| {
                        !part.is_empty()
                            && part != "."
                            && part != ".."
                            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                    })
                }))
    };
    if policy.protect.is_empty() || !policy.protect.iter().all(|path| valid_path(path)) {
        bail!("protect must list hostname paths such as / or /admin");
    }
    for paths in [&mut policy.protect, &mut policy.public_paths] {
        paths.sort();
        if paths.windows(2).any(|pair| pair[0] == pair[1]) {
            bail!("Access lists must not contain duplicates");
        }
    }
    let within = |path: &str, parent: &str| {
        (parent == "/" && path != "/") || path.strip_prefix(parent).is_some_and(|rest| rest.starts_with('/'))
    };
    if policy.protect.iter().any(|path| policy.protect.iter().any(|parent| within(path, parent))) {
        bail!("protect must not contain overlapping paths");
    }
    if !policy.public_paths.iter().all(|path| {
        path.len() <= 512
            && valid_path(path.strip_suffix("/*").unwrap_or(path))
            && policy.protect.iter().any(|parent| within(path, parent))
    }) {
        bail!("public must list paths within protect, with an optional trailing /**");
    }
    Ok(())
}

/// A lowercase hostname with at least two labels, or `*.` and one when `wildcard` is allowed.
fn check_host(host: &str, wildcard: bool) -> Result<()> {
    let bare = if wildcard { host.strip_prefix("*.").unwrap_or(host) } else { host };
    let labels: Vec<&str> = bare.split('.').collect();
    let ok = labels.len() >= 2
        && bare.len() <= 253
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        });
    if !ok {
        bail!("{host:?} must be a lowercase hostname like app.example.com");
    }
    Ok(())
}

/// Hash of the app folder without its `automata.yml`, whose settings are hashed separately.
fn hash_dir(dir: &Path) -> Result<Sha256> {
    let mut hash = Sha256::new();
    for entry in walkdir::WalkDir::new(dir).sort_by_file_name() {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path().strip_prefix(dir)?;
        if path != Path::new("automata.yml") {
            hash.update(path.to_string_lossy().as_bytes());
            hash.update([0]);
            hash.update(std::fs::read(entry.path())?);
        }
    }
    Ok(hash)
}

/// `port` or `service:port`.
fn parse_target(text: &str) -> Result<(Option<String>, u16)> {
    let (service, port) = match text.rsplit_once(':') {
        Some((service, port)) => (Some(service.to_string()), port),
        None => (None, text),
    };
    let port = port.parse().ok().with_context(|| format!("{text:?} must be a port or service:port"))?;
    Ok((service, port))
}

/// What to write instead of a form that earlier versions accepted.
fn hint(error: &str) -> Option<&'static str> {
    [
        ("unknown field `schema_version`", "remove it"),
        ("unknown field `encrypted_env`", "put encrypted values under env"),
        ("unknown field `GITHUB_WEBHOOK_SECRET`", "webhooks are gone; remove it"),
        ("unknown field `public_paths`", "it is called public now"),
        ("unknown field `timeout_seconds`", "it is called timeout now, like 5m"),
        (
            "jobs: invalid type: sequence",
            "write each job under its name, like `refresh: {schedule: ..., command: ...}`",
        ),
    ]
    .into_iter()
    .find_map(|(sign, hint)| error.contains(sign).then_some(hint))
}

fn yaml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let misnamed = path.with_extension("yaml");
    if misnamed.exists() {
        bail!("automata.yaml is not read; rename it to automata.yml");
    }
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    // A file holding only comments says nothing either.
    if serde_yaml_ng::from_str::<Value>(&text).is_ok_and(|value| value.is_null()) {
        return Ok(None);
    }
    let shown = path.components().rev().take(2).collect::<Vec<_>>();
    let shown: PathBuf = shown.into_iter().rev().collect();
    // Reading as a plain value first rejects repeated keys; reading the text again into the type
    // keeps line numbers in its errors.
    serde_yaml_ng::from_str::<Value>(&text).and_then(|_| serde_yaml_ng::from_str(&text)).map(Some).map_err(|error| {
        let error = error.to_string();
        let hint = hint(&error).map(|hint| format!(" ({hint})")).unwrap_or_default();
        anyhow::anyhow!("{}: {error}{hint}", shown.display())
    })
}

#[cfg(test)]
mod tests {
    use super::{Auth, BackupMode, check_host, load};

    const ROOT: &str = "tunnel: automata\n";

    fn write(dir: &std::path::Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let p = dir.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
    }

    /// Load an infra folder, with a root file that is not empty.
    fn infra(files: &[(&str, &str)]) -> (tempdir::Dir, super::Config) {
        let dir = tempdir::Dir::new();
        write(&dir.0, &[("automata.yml", ROOT)]);
        for (path, text) in files {
            let text = if *path == "automata.yml" { format!("{ROOT}{text}") } else { (*text).into() };
            write(&dir.0, &[(path, &text)]);
        }
        let config = load(&dir.0).unwrap();
        (dir, config)
    }

    mod tempdir {
        pub struct Dir(pub std::path::PathBuf);
        impl Dir {
            pub fn new() -> Dir {
                static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let p = std::env::temp_dir().join(format!("automata-test-{}-{n}", std::process::id()));
                let _ = std::fs::remove_dir_all(&p);
                std::fs::create_dir_all(&p).unwrap();
                Dir(p)
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn a_folder_without_a_root_file_is_not_an_empty_config() {
        for (root, error) in [
            (None, "missing or empty"),
            (Some(""), "missing or empty"),
            (Some("# nothing yet\n"), "missing or empty"),
            (Some("image: alpine\n"), "unknown field"),
            (Some("schema_version: 2\n"), "remove it"),
        ] {
            let dir = tempdir::Dir::new();
            if let Some(root) = root {
                write(&dir.0, &[("automata.yml", root)]);
            }
            let message = format!("{:#}", load(&dir.0).unwrap_err());
            assert!(message.contains(error), "{root:?}: {message}");
        }
    }

    #[test]
    fn image_apps() {
        let (_d, c) = infra(&[("apps/web/automata.yml", "image: ghcr.io/a/b:latest\nvolumes: [data:/app/data]\n")]);
        let app = &c.apps[0];
        assert_eq!(app.image.as_deref(), Some("ghcr.io/a/b:latest"));
        assert_eq!(app.volumes, ["data:/app/data"]);

        let bad = [
            ("image: a/b\nsource: {github: a/b}\n", None),
            ("image: a/b\n", Some("compose.yaml")),
            ("image: a/b\n", Some("Dockerfile")),
            ("volumes: [data:/x]\n", Some("compose.yaml")),
            ("image: a/b\nvolumes: [data]\n", None),
            ("image: a/b\nvolumes: [data:relative]\n", None),
        ];
        for (yml, extra) in bad {
            let mut files = vec![("apps/web/automata.yml", yml)];
            if let Some(f) = extra {
                files.push((if f == "Dockerfile" { "apps/web/Dockerfile" } else { "apps/web/compose.yaml" }, "x"));
            }
            let (_d, c) = infra(&files);
            assert!(c.apps.is_empty() && c.invalid.contains_key("web"), "{yml} {extra:?}");
        }
    }

    #[test]
    fn routes() {
        let root = "dashboard: {domain: automata.example.com, auth: open}\n";
        let route = |host: &str| format!("routes: {{{host}: web:80}}\n");
        let (a, c, d, e, g) = (
            route("a.example.com"),
            route("a.example.com"),
            route("automata.example.com"),
            route("/e"),
            route("Upper.example.com"),
        );
        let (_d, config) = infra(&[
            ("automata.yml", root),
            ("apps/a/automata.yml", &a),
            ("apps/c/automata.yml", &c),
            ("apps/d/automata.yml", &d),
            ("apps/e/automata.yml", &e),
            ("apps/f/automata.yml", "domains: [f.example.com]\n"),
            ("apps/g/automata.yml", &g),
        ]);
        assert_eq!(config.apps.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["a"]);
        assert_eq!(config.apps[0].domains[0].service.as_deref(), Some("web"));
        assert_eq!(config.invalid.len(), 5, "{:?}", config.invalid);
    }

    #[test]
    fn access_config_validates_scope() {
        let id = "abcdabcd-1111-2222-3333-123456789abc";
        let root =
            format!("dashboard: {{domain: automata.example.com, auth: open}}\naccess_policies: {{staff: {id}}}\n");
        let app = |host, protect, public_paths, policy| {
            format!(
                "routes:\n  {host}:\n    to: web:80\n    access:\n      policy: {policy}\n      protect: {protect}\n      public: {public_paths}\n"
            )
        };
        let good = app("app.example.com", "[/]", "[/api/*, /api]", "staff");
        let (_d, config) = infra(&[("automata.yml", &root), ("apps/web/automata.yml", &good)]);
        let spec = &config.apps[0].access["app.example.com"];
        assert_eq!(spec.public_paths, ["/api", "/api/*"]);
        assert_eq!(spec.policy_id, id);
        for bad in [
            app("'*.example.com'", "[/]", "[]", "staff"),
            app("automata.example.com", "[/]", "[]", "staff"),
            app("app.example.com", "[/admin]", "[/api]", "staff"),
            app("app.example.com", "[/admin, /admin/settings]", "[]", "staff"),
            app("app.example.com", "[/]", "[/api/../admin]", "staff"),
            app("app.example.com", "[/]", "[/api, /api]", "staff"),
            app("app.example.com", "[/]", "[]", "missing"),
        ] {
            let (_d, config) = infra(&[("automata.yml", &root), ("apps/web/automata.yml", &bad)]);
            assert!(config.invalid.contains_key("web"), "{bad}");
        }
    }

    #[test]
    fn jobs_are_validated_as_part_of_the_app_config() {
        let path = "apps/web/automata.yml";
        let app = |job: &str| format!("image: alpine\njobs:\n  Refresh: {{schedule: '0 * * * *', {job}}}\n");
        let (_dir, cfg) = infra(&[(path, &app("command: echo hi | wc, timeout: 5m"))]);
        let job = &cfg.apps[0].jobs[0];
        assert_eq!((job.name.as_str(), job.service.as_str(), job.timeout_seconds), ("Refresh", "app", 300));
        assert_eq!(job.command, ["sh", "-c", "echo hi | wc"]);
        let (_dir, cfg) = infra(&[(path, &app("command: [ls, -l], timeout: 90, service: web"))]);
        let job = &cfg.apps[0].jobs[0];
        assert_eq!(
            (&job.command[..], job.service.as_str(), job.timeout_seconds),
            (&["ls".into(), "-l".into()][..], "web", 90)
        );
        // Only the app's own Compose file could name the service, which is not read here.
        let compose = app("command: ls").replace("image: alpine\n", "");
        let (_dir, cfg) = infra(&[(path, &compose), ("apps/web/compose.yaml", "services: {}")]);
        assert_eq!(cfg.apps[0].jobs[0].service, "");
        for (job, error) in [
            ("command: ls, timeout: 2h", "1 hour"),
            ("command: ls, timeout: soon", "90s, 5m or 1h"),
            ("command: ''", "command is empty"),
            ("command: ls, timeout_seconds: 5", "called timeout now"),
        ] {
            let (_dir, cfg) = infra(&[(path, &app(job))]);
            assert!(cfg.invalid["web"].contains(error), "{job}: {}", cfg.invalid["web"]);
        }
        let (_dir, cfg) = infra(&[(path, "image: a\njobs: [{name: x, schedule: '0 * * * *', command: [ls]}]\n")]);
        assert!(cfg.invalid["web"].contains("under its name"), "{}", cfg.invalid["web"]);
    }

    #[test]
    fn only_settings_that_change_what_runs_change_the_revision() {
        let root = "backup: bkp\n";
        let app = "image: alpine\nenv: {A: one}\n";
        let load = |text: &str| {
            let (_d, c) = infra(&[("automata.yml", root), ("apps/web/automata.yml", text)]);
            c.apps[0].hash.clone()
        };
        let hash = load(app);
        let job = "jobs: {j: {schedule: '0 * * * *', command: ls}}\n";
        assert_eq!(hash, load(&format!("{app}{job}backup: true\n")));
        assert_ne!(hash, load("image: alpine\nenv: {A: two}\n"));
        assert_ne!(hash, load("image: alpine:3\nenv: {A: one}\n"));
    }

    #[test]
    fn short_forms_mean_the_same_as_long_ones() {
        let id = "abcdabcd-1111-2222-3333-123456789abc";
        let secret = crate::secrets::encrypt_with("v", "a test passphrase".to_string().into(), 4).unwrap();
        let long_root = format!(
            "dashboard: {{domain: a.example.com, auth: access}}\nbackup: {{bucket: bkp}}\naccess_policies: {{me: {id}}}\n"
        );
        let short_root = format!("dashboard: a.example.com\nbackup: bkp\naccess_policies: {{me: {id}}}\n");
        let long = format!(
            "source: {{github: o/r, branch: dev}}\nbackup: {{}}\nenv: {{PORT: '80', KEY: {secret}}}\n\
             routes:\n  w.example.com: {{to: 'web:80', access: {{policy: me, protect: [/], public: [/api, '/api/*']}}}}\n  b.example.com: {{to: 'api:81'}}\n"
        );
        let short = format!(
            "source: o/r#dev\nbackup: true\nenv: {{PORT: 80, KEY: {secret}}}\n\
             routes:\n  w.example.com: {{to: 'web:80', access: {{policy: me, public: ['/api/**']}}}}\n  b.example.com: api:81\n"
        );
        let load = |root: &str, app: &str| {
            let dir = tempdir::Dir::new();
            write(&dir.0, &[("automata.yml", root), ("apps/web/automata.yml", app)]);
            let config = super::load_checked(&dir.0, false).unwrap();
            assert!(config.invalid.is_empty(), "{:?}", config.invalid);
            let app = config.apps[0].clone();
            (config.dashboard, config.backup, app.hash, app.domains, app.access, app.backup, app.env.encrypted)
        };
        let (long, short) = (load(&long_root, &long), load(&short_root, &short));
        assert_eq!(long.6.keys().collect::<Vec<_>>(), ["KEY"]);
        assert!(long == short, "{long:#?} {short:#?}");

        // A bare policy name protects the whole hostname, and a bare port serves a generated app.
        let app = "image: nginx\nroutes:\n  w.example.com: {to: 80, access: me}\n  b.example.com: 81\n";
        let (_d, c) = infra(&[("automata.yml", &short_root), ("apps/web/automata.yml", app)]);
        assert_eq!(c.apps[0].access["w.example.com"].protect, ["/"]);
        assert!(c.apps[0].domains.iter().all(|d| d.service.as_deref() == Some("app")));
        assert_eq!(c.apps[0].domains[0].host, "w.example.com", "file order is kept");
    }

    #[test]
    fn mistakes_name_the_line_and_what_was_expected() {
        for (app, expected) in [
            ("image: a\nroutes:\n  w.example.com: web\n", &["must be a port or service:port"][..]),
            ("image: a\nroutes:\n  w.example.com:\n    to: 80\n    acces: me\n", &["unknown field `acces`", "line 5"]),
            ("image: a\nroutes:\n  w.example.com:\n    to: 80\n    access: true\n", &["or false", "line 5"]),
            ("image: a\nroutes: [{host: a.example.com}]\n", &["app.example.com: web:80", "line 2"]),
            ("image: a\nbackup: yes please\n", &["expected true, false, or a mapping", "line 2"]),
            ("image: a\nbackup:\n  mode: live\n  hooks: 1\n", &["unknown field `hooks`", "line 4"]),
            ("env: {}\nsource:\n  github: a/b\n  brnch: x\n", &["unknown field `brnch`", "line 4"]),
            ("image: a\nenv:\n  A:\n", &["write \"\" for an empty one", "line 3"]),
            ("source: myrepo\n", &["owner/repo"]),
            ("image: a\nenvs: {}\n", &["line 2"]),
            ("image: a\nencrypted_env: {}\n", &["under env"]),
            // Everything that is wrong, not only the first.
            (
                "image: a b\nvolumes: [x]\nroutes:\n  Up.example.com: 80\n  w.example.com: {to: 80, access: me}\n",
                &["image must", "volumes:", "route Up.example.com", "route w.example.com: access: access_policies"],
            ),
        ] {
            let (_d, c) = infra(&[("apps/web/automata.yml", app)]);
            let message = &c.invalid["web"];
            assert!(expected.iter().all(|part| message.contains(part)), "{app}: {message}");
        }
    }

    #[test]
    fn a_yaml_extension_is_an_error_not_an_empty_config() {
        let (_d, c) = infra(&[("apps/web/automata.yaml", "backup: true\n"), ("apps/web/compose.yaml", "services: {}")]);
        assert!(c.invalid["web"].contains("rename it"));
        let dir = tempdir::Dir::new();
        write(&dir.0, &[("automata.yaml", ROOT)]);
        assert!(format!("{:#}", load(&dir.0).unwrap_err()).contains("rename it"));
    }

    #[test]
    fn declining_access_or_backups_is_not_the_same_as_leaving_them_out() {
        let app = "image: a\nbackup: false\nroutes: {w.example.com: {to: 80, access: false}, x.example.com: 80}\n";
        let (_d, c) = infra(&[("apps/web/automata.yml", app), ("apps/api/automata.yml", "image: a\n")]);
        let web = c.apps.iter().find(|a| a.name == "web").unwrap();
        assert!(web.backup_declined && web.access.is_empty());
        assert_eq!(web.unmanaged.iter().collect::<Vec<_>>(), ["w.example.com"]);
        assert!(!c.apps.iter().find(|a| a.name == "api").unwrap().backup_declined);
    }

    #[test]
    fn root_settings() {
        let (_d, c) = infra(&[]);
        assert_eq!(c.dashboard.auth, Auth::Access, "fails closed by default");
        assert!(c.self_update);
        assert_eq!(c.image_check.as_deref(), Some("* * * * *"));
        assert_eq!(c.cleanup.as_deref(), Some("0 4 * * 0"));
        let (_d, c) = infra(&[(
            "automata.yml",
            "cleanup: false\nimage_check: false\nbackup: {bucket: bkp, prefix: /hosts/apollo}\n",
        )]);
        assert!(c.cleanup.is_none() && c.image_check.is_none());
        assert_eq!(c.backup.unwrap().prefix, "hosts/apollo/");
        assert_eq!(c.test_restore.as_deref(), Some("0 5 * * 0"));
        let (_d, c) = infra(&[("automata.yml", "backup: {bucket: bkp, test_restore: false}\n")]);
        assert_eq!(c.test_restore, None);

        for bad in [
            "dashboard: {auth: password}\n",
            "dashboard: {auth: maybe}\n",
            "backup: {bucket: bkp, prefix: ../x}\n",
            "domain: a.example.com\n",
        ] {
            let dir = tempdir::Dir::new();
            write(&dir.0, &[("automata.yml", &format!("{ROOT}{bad}"))]);
            assert!(load(&dir.0).is_err(), "{bad}");
        }
    }

    #[test]
    fn backup_modes() {
        let r = "backup: {bucket: bkp, schedule: '0 2 * * *'}\n";
        let hook = "hook: {service: db, command: dump}";
        let (b, e) = (format!("backup: {{mode: hook, {hook}}}\n"), format!("backup: {{mode: pause, {hook}}}\n"));
        let f = format!("backup: {{{hook}}}\n");
        let (_d, c) = infra(&[
            ("automata.yml", r),
            ("apps/a/automata.yml", "backup: {}\n"),
            ("apps/b/automata.yml", &b),
            ("apps/c/automata.yml", "backup: {mode: live, schedule: '0 1 * * *'}\n"),
            ("apps/d/automata.yml", "backup: {mode: hook}\n"),
            ("apps/e/automata.yml", &e),
            ("apps/f/automata.yml", &f),
        ]);
        let backup = |n: &str| c.apps.iter().find(|a| a.name == n).unwrap().backup.clone().unwrap();
        assert_eq!((backup("a").mode, backup("a").schedule.as_str()), (BackupMode::Pause, "0 2 * * *"));
        assert_eq!(backup("b").hook.unwrap().service, "db");
        assert_eq!(backup("c").mode, BackupMode::Live);
        assert_eq!(backup("f").mode, BackupMode::Hook, "a hook implies the mode");
        assert_eq!(c.invalid.keys().collect::<Vec<_>>(), ["d", "e"]);
    }

    #[test]
    fn hosts() {
        for ok in ["a.example.com", "x-1.b.co"] {
            assert!(check_host(ok, false).is_ok(), "{ok}");
        }
        assert!(check_host("*.example.com", true).is_ok());
        for bad in ["*.example.com", "localhost", "A.example.com", "-a.example.com", "a..b", "a.example.com/x"] {
            assert!(check_host(bad, false).is_err(), "{bad}");
        }
    }
}
