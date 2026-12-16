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

/// Service credentials from the root `encrypted_env`.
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
                .with_context(|| format!("encrypted_env.{key}"))?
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
    pub env: Environment,
    pub backup: Option<AppBackup>,
    pub jobs: Vec<JobSpec>,
    /// Revision of everything that changes what runs. Jobs, backup and Access settings are left
    /// out, so changing them does not redeploy the app.
    pub hash: String,
    /// The revision 0.16 computed, so upgrading does not redeploy every app. Remove after 0.17.
    pub legacy_hash: String,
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
    pub service: String,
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

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
#[schemars(title = "Automata root config")]
struct RawRoot {
    #[schemars(required, with = "u8", range(min = 2, max = 2))]
    schema_version: Option<u8>,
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
#[schemars(title = "Automata app config")]
struct RawApp {
    source: Option<RawSource>,
    image: Option<String>,
    volumes: Option<Vec<String>>,
    #[serde(default)]
    routes: Vec<RawRoute>,
    #[serde(default)]
    env: BTreeMap<String, RawEnv>,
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

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRoute {
    host: String,
    service: String,
    port: u16,
    access: Option<RawAccessSpec>,
}

/// Desired Cloudflare Access rules.
#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields, rename = "AccessSpec")]
struct RawAccessSpec {
    /// Name of a reusable policy from the root access_policies map.
    policy: String,
    protect: Vec<String>,
    #[serde(default)]
    public_paths: Vec<String>,
    /// Existing dedicated Cloudflare Access application to adopt during sync.
    application_id: Option<String>,
}

impl RawAccessSpec {
    fn resolve(self, policies: &BTreeMap<String, String>) -> Result<AccessSpec> {
        let id =
            policies.get(&self.policy).with_context(|| format!("unknown access_policies entry {:?}", self.policy))?;
        let mut policy = AccessSpec {
            policy_id: id.to_ascii_lowercase(),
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
#[serde(deny_unknown_fields)]
struct RawAppBackup {
    schedule: Option<String>,
    mode: Option<BackupMode>,
    hook: Option<BackupHook>,
}

const DEFAULT_BACKUP: &str = "0 3 * * *";
const DEFAULT_CLEANUP: &str = "0 4 * * 0";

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
        bail!("set CLOUDFLARE_API_TOKEN in the root encrypted_env to use Cloudflare routing or backups");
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
    match raw.schema_version {
        Some(2) => {}
        Some(1) => bail!("schema_version 1 is no longer supported; upgrade the infra repo to schema_version: 2"),
        _ => bail!("set schema_version: 2 in automata.yml"),
    }
    for (name, id) in &raw.access_policies {
        anyhow::ensure!(access_uuid(id), "access_policies.{name} must be a Cloudflare Access policy UUID");
    }
    let mut secrets = Secrets::default();
    let password_declared = raw.encrypted_env.dashboard_password.is_some();
    for (key, declared, destination) in [
        ("CLOUDFLARE_API_TOKEN", raw.encrypted_env.cloudflare_token, &mut secrets.cloudflare_token),
        ("DASHBOARD_PASSWORD", raw.encrypted_env.dashboard_password, &mut secrets.password),
        ("NOTIFY_WEBHOOK_URL", raw.encrypted_env.notify_url, &mut secrets.notify_url),
    ] {
        if let Some(value) = declared {
            *destination =
                crate::secrets::read_encrypted(&value, decrypt).with_context(|| format!("encrypted_env.{key}"))?;
            anyhow::ensure!(destination.as_deref() != Some(""), "encrypted_env.{key} must not be empty");
        }
    }
    if let Some(url) = &secrets.notify_url {
        anyhow::ensure!(
            url.trim().starts_with("https://") || url.trim().starts_with("http://"),
            "encrypted_env.NOTIFY_WEBHOOK_URL must be an http or https URL"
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
    let auth = dash.auth.unwrap_or(if password_declared { Auth::Password } else { Auth::Access });
    if auth == Auth::Password && decrypt && secrets.password.is_none() {
        bail!("dashboard.auth is password, so set encrypted_env.DASHBOARD_PASSWORD in the root automata.yml");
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
    let backup = raw
        .backup
        .map(|o| -> Result<_> {
            let repo = config.backup.as_ref().context("backup is on but the root automata.yml has no backup.bucket")?;
            if let Some(hook) = &o.hook {
                anyhow::ensure!(
                    !hook.service.trim().is_empty() && !hook.command.trim().is_empty(),
                    "backup.hook needs a service and command"
                );
            }
            let mode = o.mode.unwrap_or(BackupMode::Pause);
            match (mode, &o.hook) {
                (BackupMode::Hook, None) => bail!("backup.mode hook needs backup.hook"),
                (BackupMode::Pause | BackupMode::Live, Some(_)) => bail!("backup.hook requires backup.mode: hook"),
                _ => {}
            }
            let schedule = o.schedule.unwrap_or_else(|| repo.schedule.clone());
            sched::parse(&schedule).context("backup.schedule")?;
            Ok(AppBackup { schedule, mode, hook: o.hook })
        })
        .transpose()?;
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
    let mut domains = vec![];
    let mut access = BTreeMap::new();
    for RawRoute { host, service, port, access: policy } in raw.routes {
        anyhow::ensure!(port != 0, "route {host} needs a nonzero port");
        anyhow::ensure!(!service.trim().is_empty(), "route {host} needs a service");
        check_host(&host, true).context("routes")?;
        if domains.iter().any(|d: &Domain| d.host == host) {
            bail!("duplicate domain {host}");
        }
        if let Some(policy) = policy {
            check_host(&host, false).context("Access requires an exact hostname")?;
            let policy = policy.resolve(access_policies).with_context(|| format!("{host} access"))?;
            access.insert(host.clone(), policy);
        }
        domains.push(Domain { host, port, service: Some(service) });
    }
    for key in raw.encrypted_env.keys() {
        anyhow::ensure!(crate::secrets::valid_name(key), "invalid variable name in encrypted_env: {key:?}");
        anyhow::ensure!(!raw.env.contains_key(key), "{key} is declared more than once");
    }
    for key in raw.env.keys() {
        anyhow::ensure!(crate::secrets::valid_name(key), "invalid variable name in env: {key:?}");
    }
    let plain: BTreeMap<_, _> = raw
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
    for (key, ciphertext) in &raw.encrypted_env {
        crate::secrets::read_encrypted(ciphertext, decrypt).with_context(|| format!("encrypted_env.{key}"))?;
    }
    for (key, value) in &plain {
        anyhow::ensure!(!value.contains('\0'), "env.{key} contains a NUL byte");
    }
    let mut jobs = raw.jobs.unwrap_or_default();
    anyhow::ensure!(jobs.len() <= JOB_LIMIT, "an app can define at most {JOB_LIMIT} jobs");
    let mut names = BTreeSet::new();
    for job in &mut jobs {
        let label = format!("jobs.{}", job.name);
        job.validate().with_context(|| label)?;
        anyhow::ensure!(names.insert(job.name.clone()), "duplicate job name {:?}", job.name);
    }
    let env = Environment { plain, encrypted: raw.encrypted_env };

    let (mut hash, mut legacy) = hash_dir(dir)?;
    let deployed = serde_json::json!({
        "source": source, "image": raw.image, "volumes": volumes, "routes": domains, "env": env,
    });
    hash.update(b"automata-deploy-2");
    hash.update(serde_json::to_vec(&deployed)?);
    legacy.update(b"automata-schema-2");
    Ok(App {
        name: name.into(),
        dir: dir.into(),
        source,
        image: raw.image,
        volumes,
        domains,
        access,
        env,
        backup,
        jobs,
        hash: hex::encode(hash.finalize()),
        legacy_hash: hex::encode(legacy.finalize()),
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

/// Hashes of the app folder: without the app's `automata.yml`, whose settings are hashed
/// separately, and with every file as 0.16 did.
fn hash_dir(dir: &Path) -> Result<(Sha256, Sha256)> {
    let (mut files, mut all) = (Sha256::new(), Sha256::new());
    for entry in walkdir::WalkDir::new(dir).sort_by_file_name() {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path().strip_prefix(dir)?;
        let bytes = std::fs::read(entry.path())?;
        for (hash, include) in [(&mut files, path != Path::new("automata.yml")), (&mut all, true)] {
            if include {
                hash.update(path.to_string_lossy().as_bytes());
                hash.update([0]);
                hash.update(&bytes);
            }
        }
    }
    Ok((files, all))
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
    serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&text)
        .and_then(serde_yaml_ng::from_value)
        .map(Some)
        .with_context(|| shown.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::{Auth, BackupMode, check_host, load};

    const ROOT: &str = "schema_version: 2\n";

    fn write(dir: &std::path::Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let p = dir.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
    }

    /// Load an infra folder, adding the schema version to the root file.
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
    fn a_folder_without_a_schema_2_root_file_is_not_an_empty_config() {
        for (root, error) in [
            (None, "missing or empty"),
            (Some(""), "missing or empty"),
            (Some("self_update: false\n"), "set schema_version: 2"),
            (Some("schema_version: 1\n"), "no longer supported"),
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
        let route = |host: &str| format!("routes: [{{host: {host}, service: web, port: 80}}]\n");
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
                "routes:\n  - host: {host}\n    service: web\n    port: 80\n    access:\n      policy: {policy}\n      protect: {protect}\n      public_paths: {public_paths}\n"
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
        let root = "apps/web/automata.yml";
        let job = "  - name: Refresh\n    service: app\n    schedule: '0 * * * *'\n    command: [true-job]\n";
        let valid = format!("image: alpine:latest\njobs:\n{job}");
        let (_dir, cfg) = infra(&[(root, &valid)]);
        assert_eq!(cfg.apps[0].jobs[0].name, "Refresh");
        let duplicate = format!("{valid}{job}");
        let (_dir, cfg) = infra(&[(root, &duplicate)]);
        assert!(cfg.invalid["web"].contains("duplicate job name"));
        let invalid = valid.replace("0 * * * *", "every hour");
        let (_dir, cfg) = infra(&[(root, &invalid)]);
        assert!(cfg.invalid["web"].contains("schedule"));
    }

    #[test]
    fn only_settings_that_change_what_runs_change_the_revision() {
        let root = "backup: {bucket: bkp}\n";
        let app = "image: alpine\nenv: {A: one}\n";
        let load = |text: &str| {
            let (_d, c) = infra(&[("automata.yml", root), ("apps/web/automata.yml", text)]);
            (c.apps[0].hash.clone(), c.apps[0].legacy_hash.clone())
        };
        let (hash, legacy) = load(app);
        let job = "jobs: [{name: j, service: app, schedule: '0 * * * *', command: [ls]}]\n";
        let (with_job, legacy_with_job) = load(&format!("{app}{job}backup: {{}}\n"));
        assert_eq!(hash, with_job);
        assert_ne!(legacy, legacy_with_job);
        assert_ne!(hash, load("image: alpine\nenv: {A: two}\n").0);
        assert_ne!(hash, load("image: alpine:3\nenv: {A: one}\n").0);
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
