//! The infra repo: a root `automata.yml` and one folder per app under `apps/`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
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
    /// When to look for new `:latest` images.
    pub image_check: String,
    /// When to delete unused images and build cache. `None` turns it off.
    pub cleanup: Option<String>,
    pub self_update: bool,
    /// Defaults to the only account the token can see.
    pub cloudflare_account: Option<String>,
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

/// Service credentials supplied by the host.
#[derive(Clone, Default, PartialEq)]
pub struct Secrets {
    pub cloudflare_token: Option<String>,
    pub password: Option<String>,
}

/// An app's environment, including the selected host-local secrets. Values are never printed.
#[derive(Clone, Default, PartialEq)]
pub struct Vars(pub BTreeMap<String, String>);

impl std::fmt::Debug for Vars {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Vars({:?})", self.0.keys().collect::<Vec<_>>())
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
    /// The main service: gets `env`, and is the default for routes and backup hooks.
    pub service: Option<String>,
    /// Environment for the main service.
    pub env: Vars,
    pub backup: Option<AppBackup>,
    pub jobs: Option<Vec<JobSpec>>,
    /// Revision of the app's infra folder and selected secrets.
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Domain {
    pub host: String,
    pub port: u16,
    /// Defaults to the main service.
    pub service: Option<String>,
}

/// Desired Cloudflare Access rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessSpec {
    pub allow_emails: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_id: Option<String>,
    pub protect: Vec<String>,
    #[serde(default)]
    pub public_paths: Vec<String>,
    /// Existing dedicated Cloudflare Access application to adopt during sync.
    pub application_id: Option<String>,
}

/// The name a routed service answers to on the shared network: the app's name for the main
/// service, `<service>.<app>` for any service. The main service has both.
pub fn alias(app: &str, service: Option<&str>) -> String {
    match service {
        Some(s) => format!("{s}.{app}"),
        None => app.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq)]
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
    pub before: Option<String>,
    pub service: Option<String>,
}

/// How to get a consistent copy of the volumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BackupMode {
    /// Freeze the app's containers while the volumes are copied. Safe for SQLite and most
    /// databases; requests wait for a few seconds instead of failing.
    Pause,
    /// Run `before` in `service` (like a database dump into the volume), then copy while running.
    Hook,
    /// Copy while the app runs. Only for files that are never written mid-change.
    Live,
}

#[derive(JsonSchema, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawRoot {
    dashboard: Option<RawDashboard>,
    tunnel: Option<String>,
    backup: Option<RawRepo>,
    image_check: Option<String>,
    cleanup: Option<RawSchedule>,
    self_update: Option<bool>,
    cloudflare_account: Option<String>,
    /// Names mapped to reusable Cloudflare Access Allow policy UUIDs.
    #[serde(default)]
    access_policies: BTreeMap<String, String>,
    #[serde(default)]
    encrypted_env: RawRootEncryptedEnv,
}

#[derive(JsonSchema, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawRootEncryptedEnv {
    #[serde(rename = "CLOUDFLARE_API_TOKEN")]
    cloudflare_token: Option<String>,
}

pub fn schema(kind: &str) -> Result<schemars::Schema> {
    let settings = schemars::generate::SchemaSettings::draft2020_12().for_deserialize();
    Ok(match kind {
        "root" => settings.into_generator().into_root_schema_for::<RawRoot>(),
        "app" => settings.into_generator().into_root_schema_for::<RawApp>(),
        _ => bail!("schema kind must be root or app"),
    })
}

#[derive(JsonSchema, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawDashboard {
    domain: Option<String>,
    auth: Option<Auth>,
}

#[derive(JsonSchema, Deserialize)]
#[serde(untagged)]
enum RawSchedule {
    On(bool),
    Cron(String),
}

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepo {
    bucket: String,
    prefix: Option<String>,
    schedule: Option<String>,
    #[serde(default)]
    keep: Keep,
}

#[derive(JsonSchema, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawApp {
    source: Option<RawSource>,
    image: Option<String>,
    volumes: Option<Vec<String>>,
    #[serde(default)]
    domains: Vec<RawDomain>,
    service: Option<String>,
    port: Option<u16>,
    #[serde(default)]
    env: BTreeMap<String, RawEnv>,
    #[serde(default)]
    /// Names read from the server's private file for this app.
    secret_env: Vec<String>,
    /// Passphrase-encrypted values stored in Git.
    #[serde(default)]
    encrypted_env: BTreeMap<String, String>,
    backup: Option<RawAppBackup>,
    /// Recurring jobs managed by the infra repo.
    jobs: Option<Vec<JobSpec>>,
}

#[derive(JsonSchema, Deserialize)]
#[serde(untagged)]
enum RawEnv {
    String(String),
    Bool(bool),
    Number(#[schemars(with = "f64")] serde_yaml_ng::Number),
}

/// `app.example.com`, or the long form with a port or service.
#[derive(JsonSchema, Deserialize)]
#[serde(untagged)]
enum RawDomain {
    Short(String),
    Full(RawDomainFull),
}

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDomainFull {
    host: String,
    port: Option<u16>,
    service: Option<String>,
    access: Option<RawAccessSpec>,
}

/// Desired Cloudflare Access rules.
#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields, rename = "AccessSpec")]
struct RawAccessSpec {
    /// Inline allowlist. Specify either allow_emails or policy.
    allow_emails: Option<Vec<String>>,
    /// Name of a reusable policy from the root access_policies map.
    policy: Option<String>,
    protect: Vec<String>,
    #[serde(default)]
    public_paths: Vec<String>,
    /// Existing dedicated Cloudflare Access application to adopt during sync.
    application_id: Option<String>,
}

impl RawAccessSpec {
    fn resolve(self, policies: &BTreeMap<String, String>) -> Result<AccessSpec> {
        let (allow_emails, policy_id) = match (self.allow_emails, self.policy) {
            (Some(emails), None) => (emails, None),
            (None, Some(name)) => {
                let id = policies.get(&name).with_context(|| format!("unknown access_policies entry {name:?}"))?;
                (vec![], Some(id.to_ascii_lowercase()))
            }
            _ => bail!("specify exactly one of allow_emails or policy"),
        };
        let mut policy = AccessSpec {
            allow_emails,
            policy_id,
            protect: self.protect,
            public_paths: self.public_paths,
            application_id: self.application_id,
        };
        validate_access(&mut policy)?;
        Ok(policy)
    }
}

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSource {
    github: String,
    branch: Option<String>,
    commit: Option<String>,
    path: Option<String>,
}

#[derive(JsonSchema, Deserialize)]
#[serde(untagged)]
enum RawAppBackup {
    On(bool),
    Options(RawBackupOptions),
}

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBackupOptions {
    schedule: Option<String>,
    mode: Option<BackupMode>,
    before: Option<String>,
    service: Option<String>,
}

const DEFAULT_BACKUP: &str = "0 3 * * *";
const DEFAULT_CLEANUP: &str = "0 4 * * 0";

pub fn load(root: &Path) -> Result<Config> {
    load_with(root, Some(&secret_dir()), service_secrets())
}

pub fn load_checked(root: &Path, require_secrets: bool) -> Result<Config> {
    let dir = secret_dir();
    let config = load_with(root, require_secrets.then_some(dir.as_path()), service_secrets())?;
    if require_secrets
        && config.secrets.cloudflare_token.is_none()
        && (config.dashboard.domain.is_some()
            || config.backup.is_some()
            || config.apps.iter().any(|app| !app.domains.is_empty()))
    {
        bail!(
            "set CLOUDFLARE_API_TOKEN in the root encrypted_env or service environment to use Cloudflare routing or backups"
        );
    }
    Ok(config)
}

fn secret_dir() -> PathBuf {
    var("AUTOMATA_SECRETS_DIR").unwrap_or_else(|| "/etc/automata/secrets".into()).into()
}

fn service_secrets() -> Secrets {
    Secrets { cloudflare_token: var("CLOUDFLARE_API_TOKEN"), password: var("DASHBOARD_PASSWORD") }
}

fn load_with(root: &Path, secret_dir: Option<&Path>, mut secrets: Secrets) -> Result<Config> {
    let metadata = std::fs::metadata(root).with_context(|| format!("reading infra directory {}", root.display()))?;
    anyhow::ensure!(metadata.is_dir(), "{} is not an infra directory", root.display());
    let raw: RawRoot = yaml(&root.join("automata.yml"))?.unwrap_or_default();
    for (name, id) in &raw.access_policies {
        anyhow::ensure!(access_uuid(id), "access_policies.{name} must be a Cloudflare Access policy UUID");
    }
    if let Some(value) = raw.encrypted_env.cloudflare_token {
        secrets.cloudflare_token = crate::secrets::read_encrypted(&value, secret_dir.is_some())
            .context("encrypted_env.CLOUDFLARE_API_TOKEN")?;
        anyhow::ensure!(
            secrets.cloudflare_token.as_deref() != Some(""),
            "encrypted_env.CLOUDFLARE_API_TOKEN must not be empty"
        );
    }
    let image_check = raw.image_check.unwrap_or_else(|| "0 * * * *".into());
    sched::parse(&image_check).context("image_check")?;
    let cleanup = match raw.cleanup {
        None | Some(RawSchedule::On(true)) => Some(DEFAULT_CLEANUP.to_string()),
        Some(RawSchedule::On(false)) => None,
        Some(RawSchedule::Cron(c)) => Some(c),
    };
    if let Some(c) = &cleanup {
        sched::parse(c).context("cleanup")?;
    }
    let backup = raw
        .backup
        .map(|b| -> Result<_> {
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
            Ok(BackupRepo { bucket: b.bucket, prefix: prefix(b.prefix.as_deref())?, schedule, keep: b.keep })
        })
        .transpose()?;

    let dash = raw.dashboard.unwrap_or_default();
    if let Some(d) = &dash.domain {
        check_host(d, false).context("dashboard.domain")?;
    }
    let auth = dash.auth.unwrap_or(if secrets.password.is_some() { Auth::Password } else { Auth::Access });
    if auth == Auth::Password && secret_dir.is_some() && secrets.password.is_none() {
        bail!("dashboard.auth is password, so set DASHBOARD_PASSWORD in the service environment");
    }

    let mut config = Config {
        dashboard: Dashboard { domain: dash.domain, auth },
        tunnel: raw.tunnel.unwrap_or_else(|| "automata".into()),
        backup,
        image_check,
        cleanup,
        self_update: raw.self_update.unwrap_or(true),
        cloudflare_account: raw.cloudflare_account,
        secrets,
        apps: vec![],
        invalid: BTreeMap::new(),
    };

    let mut names = Vec::new();
    let apps = root.join("apps");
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
        let app = load_app(&root.join("apps").join(&name), &name, &config, secret_dir, &raw.access_policies).and_then(
            |app| {
                for d in &app.domains {
                    if let Some(owner) = owners.get(&d.host) {
                        bail!("{} is also used by {owner}", d.host);
                    }
                }
                Ok(app)
            },
        );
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
    secret_dir: Option<&Path>,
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
    let fallback = config.backup.as_ref().map_or(DEFAULT_BACKUP, |b| &b.schedule).to_string();
    let backup = match raw.backup {
        None | Some(RawAppBackup::On(false)) => None,
        Some(RawAppBackup::On(true)) => {
            Some(AppBackup { schedule: fallback, mode: BackupMode::Pause, before: None, service: None })
        }
        Some(RawAppBackup::Options(o)) => {
            let mode = o.mode.unwrap_or(if o.before.is_some() { BackupMode::Hook } else { BackupMode::Pause });
            Some(AppBackup { schedule: o.schedule.unwrap_or(fallback), mode, before: o.before, service: o.service })
        }
    };
    if let Some(b) = &backup {
        if config.backup.is_none() {
            bail!("backup is on but the root automata.yml has no backup.bucket");
        }
        sched::parse(&b.schedule).context("backup.schedule")?;
        match (b.mode, &b.before) {
            (BackupMode::Hook, None) => bail!("backup.mode hook needs backup.before"),
            (BackupMode::Pause | BackupMode::Live, Some(_)) => bail!("backup.before only runs with backup.mode hook"),
            _ => {}
        }
    }
    let backup = backup.map(|b| AppBackup { service: b.service.or_else(|| raw.service.clone()), ..b });
    if backup.as_ref().is_some_and(|b| b.before.is_some() && b.service.is_none()) {
        bail!("backup.before needs backup.service or service");
    }
    let source = raw.source.map(|s| Source {
        github: s.github,
        branch: s.branch.unwrap_or_else(|| "main".into()),
        commit: s.commit,
        path: s.path.unwrap_or_else(|| ".".into()),
    });
    if let Some(c) = source.as_ref().and_then(|s| s.commit.as_ref())
        && (c.len() != 40 || !c.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        bail!("source.commit must be a full 40-character sha");
    }
    if let Some(image) = &raw.image {
        if image.trim().is_empty() || image.contains(char::is_whitespace) {
            bail!("image must be an image reference like ghcr.io/you/app:latest");
        }
        if source.is_some() {
            bail!("use either image or source, not both");
        }
        let files = ["compose.yaml", "compose.yml", "docker-compose.yaml", "docker-compose.yml", "Dockerfile"];
        if let Some(f) = files.iter().find(|f| dir.join(f).exists()) {
            bail!("image is set, so remove {f} or drop image");
        }
    }
    let volumes = raw.volumes.unwrap_or_default();
    if !volumes.is_empty() && raw.image.is_none() {
        bail!("volumes only applies with image; put them in the compose file");
    }
    for v in &volumes {
        let mut parts = v.split(':');
        let (Some(from), Some(to)) = (parts.next(), parts.next()) else {
            bail!("volume {v:?} must look like name:/path/in/container");
        };
        if from.is_empty() || !to.starts_with('/') || parts.next().is_some_and(|o| o != "ro" && o != "rw") {
            bail!("volume {v:?} must look like name:/path/in/container");
        }
    }
    let port = raw.port.unwrap_or(3000);
    let mut domains = vec![];
    let mut access = BTreeMap::new();
    for d in raw.domains {
        let (host, dport, service, policy) = match d {
            RawDomain::Short(h) => (h, None, None, None),
            RawDomain::Full(f) => (f.host, f.port, f.service, f.access),
        };
        check_host(&host, true).context("domains")?;
        if domains.iter().any(|d: &Domain| d.host == host) {
            bail!("duplicate domain {host}");
        }
        if let Some(policy) = policy {
            check_host(&host, false).context("Access requires an exact hostname")?;
            let policy = policy.resolve(access_policies).with_context(|| format!("{host} access"))?;
            access.insert(host.clone(), policy);
        }
        domains.push(Domain { host, port: dport.unwrap_or(port), service });
    }
    let mut declared = BTreeSet::new();
    for key in &raw.secret_env {
        anyhow::ensure!(crate::secrets::valid_name(key), "invalid variable name in secret_env: {key:?}");
        anyhow::ensure!(declared.insert(key.clone()), "duplicate variable in secret_env: {key}");
        anyhow::ensure!(!raw.env.contains_key(key), "{key} is in both env and secret_env");
    }
    for key in raw.encrypted_env.keys() {
        anyhow::ensure!(crate::secrets::valid_name(key), "invalid variable name in encrypted_env: {key:?}");
        anyhow::ensure!(!declared.contains(key) && !raw.env.contains_key(key), "{key} is declared more than once");
    }
    let mut env: BTreeMap<_, _> = raw
        .env
        .into_iter()
        .map(|(key, value)| {
            let value = match value {
                RawEnv::String(s) => s,
                RawEnv::Bool(b) => b.to_string(),
                RawEnv::Number(n) => n.to_string(),
            };
            (key, value)
        })
        .collect();
    for (key, ciphertext) in raw.encrypted_env {
        if let Some(value) = crate::secrets::read_encrypted(&ciphertext, secret_dir.is_some())
            .with_context(|| format!("encrypted_env.{key}"))?
        {
            env.insert(key, value);
        }
    }
    let mut hash = hash_dir(dir)?;
    if let Some(secret_dir) = secret_dir.filter(|_| !declared.is_empty()) {
        let mut file = crate::secrets::read(secret_dir, name)?;
        let secrets: BTreeMap<_, _> = declared
            .into_iter()
            .map(|key| {
                let value = file.remove(&key).with_context(|| format!("missing {key} in {name}.env"))?;
                Ok((key, value))
            })
            .collect::<Result<_>>()?;
        if let Some(fingerprint) = crate::session::secret_revision(name, &serde_json::to_vec(&secrets)?) {
            hash.update(fingerprint);
        }
        env.extend(secrets);
    }
    let mut jobs = raw.jobs;
    if let Some(jobs) = &mut jobs {
        anyhow::ensure!(jobs.len() <= JOB_LIMIT, "an app can define at most {JOB_LIMIT} jobs");
        let mut names = BTreeSet::new();
        for job in jobs {
            let label = format!("jobs.{}", job.name);
            job.validate().with_context(|| label)?;
            anyhow::ensure!(names.insert(job.name.clone()), "duplicate job name {:?}", job.name);
        }
    }
    Ok(App {
        name: name.into(),
        dir: dir.into(),
        source,
        image: raw.image,
        volumes,
        domains,
        access,
        service: raw.service,
        env: Vars(env),
        backup,
        jobs,
        hash: hex::encode(hash.finalize()),
    })
}

pub fn access_uuid(id: &str) -> bool {
    id.len() == 36
        && id
            .bytes()
            .enumerate()
            .all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
}

fn validate_access(policy: &mut AccessSpec) -> Result<()> {
    if policy.policy_id.is_none()
        && (policy.allow_emails.is_empty()
            || !policy.allow_emails.iter().all(|email| {
                let Some((local, domain)) = email.split_once('@') else { return false };
                !local.is_empty()
                    && local.bytes().all(|b| b.is_ascii_alphanumeric() || b"._%+-".contains(&b))
                    && check_host(domain, false).is_ok()
            }))
    {
        bail!("allow_emails must list at least one individual email address");
    }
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
    for paths in [&mut policy.allow_emails, &mut policy.protect, &mut policy.public_paths] {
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
        bail!("public_paths must list paths within protect, with an optional trailing /*");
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

fn hash_dir(dir: &Path) -> Result<Sha256> {
    let mut h = Sha256::new();
    for entry in walkdir::WalkDir::new(dir).sort_by_file_name() {
        let entry = entry?;
        if entry.file_type().is_file() {
            h.update(entry.path().strip_prefix(dir)?.to_string_lossy().as_bytes());
            h.update([0]);
            h.update(std::fs::read(entry.path())?);
        }
    }
    Ok(h)
}

fn yaml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    let shown = path.components().rev().take(2).collect::<Vec<_>>();
    let shown: PathBuf = shown.into_iter().rev().collect();
    serde_yaml_ng::from_str(&text).map(Some).with_context(|| shown.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::{Auth, BackupMode, check_host, load};

    fn infra(files: &[(&str, &str)]) -> (tempdir::Dir, super::Config) {
        let dir = tempdir::Dir::new();
        for (path, text) in files {
            let p = dir.0.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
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
    fn domains() {
        let r = "dashboard: {domain: automata.example.com, auth: open}\n";
        let app = "domains:\n  - blog.example.com\n  - {host: api.example.com, port: 8080, service: api}\nport: 80\n";
        let (_d, c) = infra(&[("automata.yml", r), ("apps/web/automata.yml", app)]);
        let d = &c.apps[0].domains;
        assert_eq!((d[0].host.as_str(), d[0].port, d[0].service.as_deref()), ("blog.example.com", 80, None));
        assert_eq!((d[1].host.as_str(), d[1].port, d[1].service.as_deref()), ("api.example.com", 8080, Some("api")));

        // The same hostname twice, the dashboard's, a path, or not a hostname.
        let (_d, c) = infra(&[
            ("automata.yml", r),
            ("apps/a/automata.yml", "domains: [a.example.com]\n"),
            ("apps/c/automata.yml", "domains: [a.example.com]\n"),
            ("apps/d/automata.yml", "domains: [automata.example.com]\n"),
            ("apps/e/automata.yml", "domains: [/e]\n"),
            ("apps/f/automata.yml", "path: /f\n"),
            ("apps/g/automata.yml", "domains: [Upper.example.com]\n"),
        ]);
        assert_eq!(c.apps.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["a"]);
        assert_eq!(c.invalid.len(), 5, "{:?}", c.invalid);
    }

    #[test]
    fn access_preview_config_validates_scope() {
        let policy = |host, protect, public_paths| {
            format!(
                "domains:\n  - host: {host}\n    access:\n      allow_emails: [owner@example.com]\n      protect: {protect}\n      public_paths: {public_paths}\n"
            )
        };
        let root = "dashboard: {domain: automata.example.com, auth: open}\n";
        let good = policy("app.example.com", "[/]", "[/api/*, /api]");
        let (_d, config) = infra(&[("automata.yml", root), ("apps/web/automata.yml", &good)]);
        assert_eq!(config.apps[0].access["app.example.com"].public_paths, ["/api", "/api/*"]);
        for bad in [
            policy("'*.example.com'", "[/]", "[]"),
            policy("automata.example.com", "[/]", "[]"),
            policy("app.example.com", "[/admin]", "[/api]"),
            policy("app.example.com", "[/admin, /admin/settings]", "[]"),
            policy("app.example.com", "[/]", "[/api/../admin]"),
            policy("app.example.com", "[/]", "[/api, /api]"),
        ] {
            let (_d, config) = infra(&[("automata.yml", root), ("apps/web/automata.yml", &bad)]);
            assert!(config.invalid.contains_key("web"), "{bad}");
        }
    }

    #[test]
    fn access_policy_resolves_the_root_name() {
        let id = "abcdabcd-1111-2222-3333-123456789abc";
        let root = format!("access_policies: {{staff: {id}}}");
        let app = |rules| format!("domains:\n - host: app.example.com\n   access:\n     protect: [/]\n     {rules}\n");
        let valid = app("policy: staff");
        let (_dir, cfg) = infra(&[("automata.yml", &root), ("apps/web/automata.yml", &valid)]);
        let policy = &cfg.apps[0].access["app.example.com"];
        assert_eq!(policy.policy_id.as_deref(), Some(id));
        assert!(policy.allow_emails.is_empty());

        for (rules, error) in [
            ("policy: missing", "unknown access_policies entry"),
            ("policy: staff\n     allow_emails: [owner@example.com]", "exactly one"),
        ] {
            let invalid = app(rules);
            let (_dir, cfg) = infra(&[("automata.yml", &root), ("apps/web/automata.yml", &invalid)]);
            assert!(cfg.invalid["web"].contains(error));
        }
    }

    #[test]
    fn yaml_jobs_are_validated_as_part_of_the_app_config() {
        let root = "apps/web/automata.yml";
        let job = "  - name: Refresh\n    service: app\n    schedule: '0 * * * *'\n    command: [true-job]\n";
        let valid = format!("image: alpine:latest\njobs:\n{job}");
        let (_dir, cfg) = infra(&[(root, &valid)]);
        assert_eq!(cfg.apps[0].jobs.as_ref().unwrap()[0].name, "Refresh");
        let duplicate = format!("{valid}{job}");
        let (_dir, cfg) = infra(&[(root, &duplicate)]);
        assert!(cfg.invalid["web"].contains("duplicate job name"));
        let invalid = valid.replace("0 * * * *", "every hour");
        let (_dir, cfg) = infra(&[(root, &invalid)]);
        assert!(cfg.invalid["web"].contains("schedule"));
    }

    #[test]
    fn root_settings() {
        let (_d, c) = infra(&[]);
        assert_eq!(c.dashboard.auth, Auth::Access, "fails closed by default");
        assert!(c.self_update);
        assert_eq!(c.cleanup.as_deref(), Some("0 4 * * 0"));
        let (_d, c) = infra(&[("automata.yml", "cleanup: false\nbackup: {bucket: bkp, prefix: /hosts/apollo}\n")]);
        assert_eq!(c.cleanup, None);
        assert_eq!(c.backup.unwrap().prefix, "hosts/apollo/");

        for bad in [
            "dashboard: {auth: password}\n",
            "dashboard: {auth: maybe}\n",
            "backup: {bucket: bkp, prefix: ../x}\n",
            "domain: a.example.com\n",
        ] {
            let dir = tempdir::Dir::new();
            std::fs::write(dir.0.join("automata.yml"), bad).unwrap();
            assert!(load(&dir.0).is_err(), "{bad}");
        }
    }

    #[test]
    fn host_secrets_validate_without_files_and_track_only_declared_values() {
        use std::os::unix::fs::PermissionsExt;

        let (repo, _) = infra(&[]);
        let app = repo.0.join("apps/web");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("automata.yml"), "secret_env: [API_KEY]\n").unwrap();
        let host = tempdir::Dir::new();
        let read = |dir| super::load_with(&repo.0, dir, super::Secrets::default()).unwrap();
        assert!(read(None).invalid.is_empty());
        assert!(read(Some(&host.0)).invalid.contains_key("web"));

        std::fs::set_permissions(&host.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::session::init(&host.0).unwrap();
        let file = host.0.join("web.env");
        let write = |value| std::fs::write(&file, value).unwrap();
        write("API_KEY=$literal#hash\nUNUSED=old\n");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read(Some(&host.0)).invalid["web"].contains("private regular file"));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let config = read(Some(&host.0));
        assert_eq!(config.apps[0].env.0["API_KEY"], "$literal#hash");
        assert!(!config.apps[0].env.0.contains_key("UNUSED"));
        let revision = &config.apps[0].hash;
        write("API_KEY=$literal#hash\nUNUSED=changed\n");
        assert_eq!(&read(Some(&host.0)).apps[0].hash, revision);
        write("API_KEY=\"first\\nsecond\"\n");
        let rotated = read(Some(&host.0));
        assert_eq!(rotated.apps[0].env.0["API_KEY"], "first\nsecond");
        assert_ne!(&rotated.apps[0].hash, revision);

        write("UNUSED=x\n");
        assert!(read(Some(&host.0)).invalid["web"].contains("missing API_KEY"));
        write("API_KEY=\"invalid\\q\"\n");
        let config = read(Some(&host.0));
        assert!(config.invalid["web"].contains("invalid quoted value for API_KEY"));
        assert!(!config.invalid["web"].contains("invalid\\q"));
        std::fs::write(app.join("automata.yml"), "env: {API_KEY: example}\nsecret_env: [API_KEY]\n").unwrap();
        assert!(read(None).invalid["web"].contains("both env and secret_env"));
    }

    #[test]
    fn backup_modes() {
        let r = "backup: {bucket: bkp}\n";
        let (_d, c) = infra(&[
            ("automata.yml", r),
            ("apps/a/automata.yml", "backup: true\n"),
            ("apps/b/automata.yml", "service: db\nbackup: {before: pg_dump}\n"),
            ("apps/c/automata.yml", "backup: {mode: live, schedule: '0 1 * * *'}\n"),
            ("apps/d/automata.yml", "backup: {mode: hook}\n"),
            ("apps/e/automata.yml", "backup: {mode: pause, before: x, service: db}\n"),
            ("apps/f/automata.yml", "backup: {before: x}\n"),
        ]);
        let mode = |n: &str| c.apps.iter().find(|a| a.name == n).unwrap().backup.as_ref().unwrap().mode;
        assert_eq!(mode("a"), BackupMode::Pause);
        assert_eq!(mode("b"), BackupMode::Hook);
        assert_eq!(mode("c"), BackupMode::Live);
        assert_eq!(c.invalid.keys().collect::<Vec<_>>(), ["d", "e", "f"]);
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
