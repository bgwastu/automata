//! Deployment history and the local Compose files and images needed for rollback.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::{App, Domain};
use crate::ctx::{Ctx, Release, now_ms, write_private};
use crate::deploy::{self, Target};
use crate::docker::{self, docker};

const HISTORY_LIMIT: usize = 20;
const RELEASE_LIMIT: usize = 5;
const LOG_BYTES: usize = 48 * 1024;
const IMAGE_GUARD: &str = "automata.retained-image";

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Imported,
    Deploy,
    ImageUpdate,
    Rollback,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Deployment {
    pub id: String,
    pub kind: Kind,
    pub at: i64,
    pub rev: String,
    pub commit: Option<String>,
    #[serde(default)]
    pub source: Option<crate::commits::Repository>,
    pub infra: Option<String>,
    pub images: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub image_names: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub updated_services: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub image_refs: BTreeMap<String, Vec<String>>,
    /// What registry images say about themselves, by service.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub image_info: BTreeMap<String, ImageInfo>,
    pub error: Option<String>,
    #[serde(default)]
    pub logs: Vec<String>,
    /// Set when read from the database, where logs are kept apart.
    #[serde(skip)]
    pub has_logs: bool,
    /// Present while this attempt's Compose files and images are retained.
    pub release: Option<Release>,
}

/// The version and source an image was built from, as its labels state.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ImageInfo {
    pub version: Option<String>,
    pub revision: Option<String>,
    pub source: Option<crate::commits::Repository>,
}

impl ImageInfo {
    /// `image` is the reference the labels belong to. An image inherits the labels of its base, so
    /// they count only when the source has the same owner as the image.
    fn from_labels(image: &str, labels: &BTreeMap<String, String>) -> Self {
        let label = |name: &str| {
            labels.get(&format!("org.opencontainers.image.{name}")).map(|v| v.trim()).filter(|v| !v.is_empty())
        };
        let owner = image_repository(image).rsplit('/').nth(1).unwrap_or_default();
        let source = label("source").and_then(crate::commits::Repository::from_url);
        let own = |source: &crate::commits::Repository| {
            source.repo.split('/').next().is_some_and(|of| of.eq_ignore_ascii_case(owner))
        };
        let Some(source) = source.filter(own) else { return Self::default() };
        // Build tools put the branch or tag here when there is no real version.
        let version =
            label("version").filter(|v| v.len() <= 40 && !matches!(*v, "latest" | "main" | "master" | "edge"));
        let revision = label("revision").filter(|v| v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit()));
        Self { version: version.map(str::to_string), revision: revision.map(str::to_string), source: Some(source) }
    }
}

impl Deployment {
    pub fn new(kind: Kind, target: &Target) -> Self {
        let at = now_ms();
        let mut suffix = [0u8; 8];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut suffix).expect("system randomness");
        Self {
            id: format!("{at}-{}", hex::encode(suffix)),
            kind,
            at,
            rev: target.rev.clone(),
            commit: target.commit.clone(),
            source: target.source.clone(),
            infra: target.infra.clone(),
            images: BTreeMap::new(),
            image_names: BTreeMap::new(),
            updated_services: Vec::new(),
            image_refs: BTreeMap::new(),
            image_info: BTreeMap::new(),
            error: None,
            logs: Vec::new(),
            has_logs: false,
            release: None,
        }
    }

    pub fn from_release(kind: Kind, release: &Release) -> Self {
        Self::new(
            kind,
            &Target {
                rev: release.rev.clone(),
                commit: release.commit.clone(),
                source: release.source.clone(),
                infra: release.infra.clone(),
            },
        )
    }

    fn same_release(&self, other: &Self) -> bool {
        self.release.as_ref().map(|r| &r.dir) == other.release.as_ref().map(|r| &r.dir) && self.images == other.images
    }
}

pub fn domains(ctx: &Ctx, app: &App) -> Vec<Domain> {
    ctx.app(&app.name, |s| s.current.as_ref().filter(|_| s.rollback_hold).and_then(|r| r.domains.clone()))
        .unwrap_or_else(|| app.domains.clone())
}

pub fn can_rollback(history: &[Deployment], active: Option<&str>, entry: &Deployment) -> bool {
    entry.release.is_some()
        && history.iter().any(|current| {
            Some(current.id.as_str()) == active && current.release.is_some() && !current.same_release(entry)
        })
}

/// The app's history, newest first.
pub fn list(ctx: &Ctx, name: &str) -> Vec<Deployment> {
    ctx.operations.deployments(name).unwrap_or_else(|error| {
        tracing::error!("{name}: reading deployment history: {error:#}");
        Vec::new()
    })
}

pub fn get(ctx: &Ctx, name: &str, id: &str) -> Option<Deployment> {
    ctx.operations.deployment(name, id).unwrap_or_else(|error| {
        tracing::error!("{name}: reading deployment history: {error:#}");
        None
    })
}

pub fn active(ctx: &Ctx, name: &str) -> Option<Deployment> {
    let id = ctx.app(name, |app| app.active_deployment.clone())?;
    get(ctx, name, &id)
}

pub async fn seed(ctx: &Ctx, name: &str, domains: Option<&[Domain]>) {
    let Some(mut release) =
        ctx.app(name, |app| if app.active_deployment.is_none() { app.current.clone() } else { None })
    else {
        return;
    };
    if release.domains.is_none() {
        release.domains = domains.map(<[Domain]>::to_vec);
    }
    let mut entry = Deployment::from_release(Kind::Imported, &release);
    entry.at = release.at;
    capture(ctx, name, &mut entry, &release).await;
    finish(ctx, name, entry, Some(release), false).await;
}

/// Save the attempt before changing containers so startup can restore the previous release.
pub async fn begin(ctx: &Ctx, name: &str, entry: &Deployment) -> Result<()> {
    ctx.app(name, |app| app.pending_deployment = Some(entry.clone()));
    if !ctx.save_state().await {
        ctx.app(name, |app| app.pending_deployment = None);
        bail!("could not save the deployment transaction");
    }
    Ok(())
}

pub async fn recover(ctx: &Ctx) {
    let pending = ctx.state(|state| {
        state
            .apps
            .iter()
            .filter_map(|(name, app)| Some((name.clone(), app.pending_deployment.clone()?)))
            .collect::<Vec<_>>()
    });
    for (name, mut entry) in pending {
        ctx.log_clear(&name);
        let mut message = "Automata stopped before this deployment finished".to_string();
        ctx.log(&name, &message);
        let staged = entry.release.take();
        let current = ctx.app(&name, |app| app.current.clone());
        let log = |line: &str| ctx.log(&name, line);
        let recovery = async {
            if let Some(prior) = active(ctx, &name).filter(|d| d.release.is_some()) {
                start(ctx, &name, &prior).await
            } else if let Some(prior) = current {
                deploy::start(ctx, &name, deploy::compose(&name, &prior, deploy::UP)?).await
            } else if let Some(staged) = staged {
                docker::must(deploy::compose(&name, &staged, &["down", "--remove-orphans"])?, log).await
            } else {
                Ok(())
            }
        }
        .await;
        if let Err(error) = recovery {
            message.push_str(&format!("\nRecovery failed: {error:#}"));
            ctx.log(&name, format!("recovery failed: {error:#}"));
        } else {
            ctx.log(&name, "recovery complete");
        }
        entry.error = Some(message.clone());
        ctx.app(&name, |app| app.error = Some(message));
        finish(ctx, &name, entry, None, true).await;
    }
}

/// Record the attempt and, if it now runs, make it the active release before pruning old builds.
pub async fn finish(ctx: &Ctx, name: &str, mut entry: Deployment, current: Option<Release>, with_logs: bool) {
    if with_logs {
        entry.logs = ctx.log_tail(name, LOG_BYTES);
    }
    let recorded = ctx.operations.add_deployment(name, &entry);
    if let Err(error) = &recorded {
        tracing::error!("{name}: recording the deployment: {error:#}");
    }
    let replaced = current.is_some();
    ctx.app(name, |app| {
        app.pending_deployment = None;
        if let Some(release) = current {
            app.current = Some(release);
            app.active_deployment = Some(entry.id.clone());
        }
    });
    if ctx.save_state().await && replaced && recorded.is_ok() {
        prune_builds(ctx, name).await;
    }
}

/// Apply the history limits and delete the build folders nothing refers to anymore. Deletes
/// nothing unless the history could be read and saved.
async fn prune_builds(ctx: &Ctx, name: &str) {
    let (active, current) =
        ctx.app(name, |app| (app.active_deployment.clone(), app.current.as_ref().map(|c| c.dir.clone())));
    let result = ctx.operations.deployments(name).and_then(|mut history| {
        limit(&mut history, active.as_deref());
        ctx.operations.retain_deployments(name, &history)?;
        Ok(history)
    });
    let history = match result {
        Ok(history) => history,
        Err(error) => return tracing::error!("{name}: pruning deployment history: {error:#}"),
    };
    let keep: BTreeSet<PathBuf> =
        current.into_iter().chain(history.into_iter().filter_map(|d| d.release).map(|r| r.dir)).collect();
    let Ok(mut dirs) = tokio::fs::read_dir(ctx.builds(name)).await else { return };
    while let Ok(Some(dir)) = dirs.next_entry().await {
        if !keep.contains(&dir.path()) {
            let _ = tokio::fs::remove_dir_all(dir.path()).await;
        }
    }
}

fn limit(history: &mut Vec<Deployment>, active: Option<&str>) {
    let mut kept = BTreeSet::new();
    if let Some(d) = history.iter().find(|d| Some(d.id.as_str()) == active)
        && let Some(release) = &d.release
    {
        kept.insert((release.dir.clone(), d.images.clone()));
    }
    for d in history.iter_mut() {
        if let Some(release) = &d.release {
            let key = (release.dir.clone(), d.images.clone());
            if kept.len() < RELEASE_LIMIT || kept.contains(&key) {
                kept.insert(key);
            } else {
                d.release = None;
            }
        }
    }
    let mut count = 0;
    let mut represented = BTreeSet::new();
    history.retain(|d| {
        count += 1;
        let first = d.release.as_ref().is_some_and(|r| represented.insert((r.dir.clone(), d.images.clone())));
        count <= HISTORY_LIMIT || first || Some(d.id.as_str()) == active
    });
}

pub async fn capture(ctx: &Ctx, name: &str, entry: &mut Deployment, release: &Release) {
    let result = async {
        if !tokio::fs::try_exists(&release.compose).await? {
            bail!("the Compose file is missing");
        }
        entry.images = service_images(name).await?;
        if entry.images.is_empty() {
            bail!("there are no service images to retain");
        }
        pin_images(&entry.images).await?;
        entry.release = Some(release.clone());
        match registry_refs(name, release, entry).await {
            Ok(()) => {}
            Err(error) => tracing::warn!("{name}: could not record registry image references: {error:#}"),
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!("{name}: could not retain release for rollback: {error:#}");
        if !matches!(entry.kind, Kind::Imported) {
            ctx.log(name, format!("could not retain release for rollback: {error:#}"));
        }
    }
}

#[derive(Deserialize)]
struct Config {
    #[serde(rename = "Labels")]
    labels: Option<BTreeMap<String, String>>,
}

async fn registry_refs(name: &str, release: &Release, entry: &mut Deployment) -> Result<()> {
    let compose: serde_json::Value =
        serde_json::from_str(&docker::output(deploy::compose(name, release, &["config", "--format", "json"])?).await?)?;
    let services = entry
        .images
        .iter()
        .filter_map(|(service, id)| {
            let spec = &compose["services"][service];
            if spec.get("build").is_some() {
                return None;
            }
            Some((service, id.as_str(), spec["image"].as_str()?))
        })
        .collect::<Vec<_>>();
    entry.image_names = services.iter().map(|(service, _, name)| ((*service).clone(), (*name).into())).collect();
    if services.is_empty() {
        return Ok(());
    }
    let ids: BTreeSet<_> = services.iter().map(|(_, id, _)| *id).collect();
    let output = docker::output(docker(
        ["image", "inspect", "-f", "{{.Id}} {{json .RepoDigests}} {{json .Config}}"].into_iter().chain(ids),
    ))
    .await?;
    let mut refs = BTreeMap::new();
    for line in output.lines() {
        let (id, json) = line.split_once(' ').context("unexpected Docker image inspect output")?;
        let mut parts = serde_json::Deserializer::from_str(json);
        let mut digests = Option::<Vec<String>>::deserialize(&mut parts)?.unwrap_or_default();
        // Docker leaves the key out for an image without labels, which a template cannot ask for.
        let labels = Config::deserialize(&mut parts)?.labels.unwrap_or_default();
        for (service, _, name) in services.iter().filter(|(_, image, _)| *image == id) {
            entry.image_info.insert((*service).clone(), ImageInfo::from_labels(name, &labels));
        }
        digests.sort_unstable();
        digests.dedup();
        if !digests.is_empty() {
            refs.insert(id, digests);
        }
    }
    entry.image_refs = services
        .into_iter()
        .filter_map(|(service, id, name)| {
            let repository = image_repository(name);
            let digests: Vec<_> =
                refs.get(id)?.iter().filter(|reference| image_repository(reference) == repository).cloned().collect();
            (!digests.is_empty()).then(|| (service.clone(), digests))
        })
        .collect();
    Ok(())
}

fn image_repository(reference: &str) -> &str {
    let name = reference.split_once('@').map_or(reference, |(name, _)| name);
    let repo = match name.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => repo,
        _ => name,
    };
    let repo = repo.strip_prefix("docker.io/").or_else(|| repo.strip_prefix("index.docker.io/")).unwrap_or(repo);
    repo.strip_prefix("library/").unwrap_or(repo)
}

async fn service_images(name: &str) -> Result<BTreeMap<String, String>> {
    let filter = format!("label=com.docker.compose.project={name}");
    let ids =
        docker::output(docker(["ps", "-aq", "--filter", &filter, "--filter", "label=com.docker.compose.oneoff=False"]))
            .await?;
    if ids.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let format = r#"{{index .Config.Labels "com.docker.compose.service"}} {{.Image}}"#;
    let out = docker::output(docker(["inspect", "-f", format].into_iter().chain(ids.split_whitespace()))).await?;
    let mut images = BTreeMap::new();
    for line in out.lines() {
        let (service, image) = line.split_once(' ').context("unexpected Docker inspect output")?;
        image_key(image)?;
        if images.insert(service.to_string(), image.to_string()).is_some_and(|old| old != image) {
            bail!("service {service} has containers using different image IDs");
        }
    }
    Ok(images)
}

pub fn image_key(image: &str) -> Result<&str> {
    image
        .strip_prefix("sha256:")
        .filter(|key| key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()))
        .context("unexpected Docker image ID")
}

async fn pin_images(images: &BTreeMap<String, String>) -> Result<()> {
    let unique: BTreeSet<_> = images.values().collect();
    for image in unique {
        let key = image_key(image)?;
        let guard = format!("automata-retained-{key}");
        let tag = format!("automata-retained:{key}");
        docker::output(docker(["image", "tag", image, &tag])).await?;
        match docker::output(docker(["container", "inspect", "-f", "{{.Image}}", &guard])).await {
            Ok(id) if id.trim() == image => {}
            Ok(_) => bail!("image retention container {guard} has the wrong image"),
            Err(_) => {
                docker::output(docker([
                    "create",
                    "--name",
                    &guard,
                    "--label",
                    IMAGE_GUARD,
                    "--network",
                    "none",
                    "--no-healthcheck",
                    "--entrypoint",
                    "/unused",
                    &tag,
                ]))
                .await?;
            }
        }
    }
    Ok(())
}

/// Release the images no retained deployment needs, and delete them if nothing else uses them.
pub async fn prune_guards(ctx: &Ctx) -> Result<()> {
    let keep = ctx.operations.retained_images()?;
    let guards = docker::output(docker(["ps", "-aq", "--filter", &format!("label={IMAGE_GUARD}")])).await?;
    for guard in guards.split_whitespace() {
        let image = docker::output(docker(["container", "inspect", "-f", "{{.Image}}", guard])).await?;
        let image = image.trim();
        if !keep.contains(image) {
            docker::output(docker(["container", "rm", "-v", guard])).await?;
            // Both fail harmlessly while another tag or a container still needs the image.
            let _ = docker::output(docker(["image", "rm", &format!("automata-retained:{}", image_key(image)?)])).await;
            let _ = docker::output(docker(["image", "rm", image])).await;
        }
    }
    Ok(())
}

pub async fn start(ctx: &Ctx, name: &str, entry: &Deployment) -> Result<()> {
    up(ctx, name, entry, &[]).await?;
    if service_images(name).await? != entry.images {
        bail!("running images do not match the saved deployment");
    }
    Ok(())
}

/// Start the deployment from its retained images: only `services`, or all of it when empty.
async fn up(ctx: &Ctx, name: &str, entry: &Deployment, services: &[&str]) -> Result<()> {
    let release = entry.release.as_ref().context("this release is no longer retained")?;
    pin_images(&entry.images).await?;
    let images = entry
        .images
        .iter()
        .map(|(service, image)| {
            Ok((service.clone(), json!({ "image": format!("automata-retained:{}", image_key(image)?) })))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let file = release.dir.join("rollback.json");
    write_private(&file, &serde_json::to_vec(&json!({ "services": images }))?).await?;
    let mut args = deploy::SWITCH.to_vec();
    if !services.is_empty() {
        // Containers that are still there stay as they are.
        args.push("--no-deps");
        args.extend(services);
    }
    let result = match deploy::compose_with(name, release, Some(&file), &args) {
        Ok(command) => deploy::start(ctx, name, command).await,
        Err(error) => Err(error),
    };
    let _ = tokio::fs::remove_file(file).await;
    result?;
    deploy::settled(ctx, name).await
}

/// Services of the active deployment without any container, as after `docker rm` or
/// `docker compose down`. A container that stopped is not missing: some are meant to.
pub fn missing(ctx: &Ctx, name: &str, containers: &[docker::Container]) -> Vec<String> {
    let present: BTreeSet<_> = containers.iter().filter(|c| c.app == name).map(|c| c.service.as_str()).collect();
    match active(ctx, name) {
        Some(entry) if !entry.images.is_empty() => {
            entry.images.into_keys().filter(|service| !present.contains(service.as_str())).collect()
        }
        _ if present.is_empty() => vec!["every service".into()],
        _ => Vec::new(),
    }
}

/// Bring back what the active deployment ran, without touching the containers that are there.
/// `false` when nothing was missing after all.
pub async fn repair(ctx: &Ctx, name: &str, start_stopped: bool) -> Result<bool> {
    let containers: Vec<_> = docker::containers().await?.into_iter().filter(|c| c.app == name).collect();
    let missing = missing(ctx, name, &containers);
    let stopped = !containers.iter().any(|c| c.state == "running");
    if missing.is_empty() && !(stopped && start_stopped) {
        return Ok(false);
    }
    ctx.log_clear(name);
    match missing.is_empty() {
        true => ctx.log(name, "starting the stopped app"),
        false => ctx.log(name, format!("recreating missing containers: {}", missing.join(", "))),
    }
    let current = ctx.app(name, |app| app.current.clone()).context("not deployed")?;
    let entry = active(ctx, name).filter(|entry| entry.release.is_some());
    let retained = match &entry {
        Some(entry) if stopped => start(ctx, name, entry).await,
        Some(entry) => up(ctx, name, entry, &missing.iter().map(String::as_str).collect::<Vec<_>>()).await,
        None => Err(anyhow::anyhow!("no retained release")),
    };
    let Err(error) = retained else { return Ok(true) };
    // The retained images can be gone too, as after `docker system prune -a`.
    ctx.log(name, format!("{error:#}; building and pulling the release again"));
    deploy::start(ctx, name, deploy::compose(name, &current, deploy::UP)?).await?;
    deploy::settled(ctx, name).await?;
    let mut entry = Deployment::from_release(Kind::Deploy, &current);
    capture(ctx, name, &mut entry, &current).await;
    finish(ctx, name, entry, Some(current), true).await;
    Ok(true)
}

pub async fn rollback(ctx: &Ctx, name: &str, id: &str) -> Result<()> {
    let previous =
        active(ctx, name).filter(|d| d.release.is_some()).context("the current deployment cannot be restored")?;
    let selected = get(ctx, name, id).filter(|d| d.release.is_some()).context("this release is no longer retained")?;
    if previous.same_release(&selected) {
        bail!("this deployment is already running");
    }
    let mut current = selected.release.clone().context("this release is no longer retained")?;
    let mut entry = Deployment::from_release(Kind::Rollback, &current);
    ctx.log_clear(name);
    ctx.log(name, format!("rolling back to {}", selected.rev));
    begin(ctx, name, &entry).await?;
    match start(ctx, name, &selected).await {
        Ok(()) => {
            current.at = now_ms();
            entry.images = selected.images;
            entry.image_names = selected.image_names;
            entry.image_info = selected.image_info;
            entry.image_refs = selected.image_refs;
            entry.release = Some(current.clone());
            ctx.app(name, |app| {
                app.rollback_hold = true;
                app.failed = None;
                app.retry = None;
                app.error = None;
            });
            ctx.log(name, "rollback complete");
            finish(ctx, name, entry, Some(current), true).await;
            ctx.reconcile();
            Ok(())
        }
        Err(error) => {
            let mut message = format!("{error:#}");
            ctx.log(name, format!("rollback failed: {message}"));
            ctx.log(name, "restoring the previous deployment");
            if let Err(restore) = start(ctx, name, &previous).await {
                message.push_str(&format!("\nRestoring the previous deployment failed: {restore:#}"));
                ctx.log(name, format!("recovery failed: {restore:#}"));
            }
            entry.error = Some(message.clone());
            ctx.app(name, |app| app.error = Some(message.clone()));
            finish(ctx, name, entry, None, true).await;
            bail!("{message}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(i: usize, release: Option<usize>) -> Deployment {
        let rev = i.to_string();
        let mut entry = Deployment::new(Kind::Deploy, &Target { rev, commit: None, source: None, infra: None });
        entry.id = i.to_string();
        entry.release = release.map(|n| Release {
            rev: n.to_string(),
            commit: None,
            source: None,
            infra: None,
            dir: PathBuf::from(n.to_string()),
            compose: PathBuf::from("compose.yaml"),
            at: 0,
            domains: None,
        });
        entry
    }

    #[test]
    fn history_keeps_active_and_previous_releases_even_after_many_failures() {
        let mut history: Vec<_> = (0..40).map(|i| entry(i, None)).collect();
        history.extend((40..48).map(|i| entry(i, Some(i))));
        limit(&mut history, Some("47"));
        let retained: Vec<_> = history.iter().filter(|e| e.release.is_some()).map(|e| e.id.as_str()).collect();
        assert_eq!(retained, ["40", "41", "42", "43", "47"]);
        assert_eq!(history.len(), HISTORY_LIMIT + RELEASE_LIMIT);
    }

    #[test]
    fn repeated_rollbacks_do_not_grow_history_or_offer_the_running_release() {
        let mut deployments: Vec<_> = (0..40).map(|i| entry(i, Some(i % 2))).collect();
        limit(&mut deployments, Some("0"));
        assert_eq!(deployments.len(), HISTORY_LIMIT);
        assert!(!can_rollback(&deployments, Some("0"), &deployments[2]));
        assert!(can_rollback(&deployments, Some("0"), &deployments[1]));
    }

    #[test]
    fn history_round_trips_through_the_database() {
        let path = std::env::temp_dir().join(format!("automata-history-test-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let db = crate::operations::Operations::open(&path.join("operations.sqlite")).unwrap();
        let mut newest = entry(2, Some(2));
        newest.logs = vec!["one".into(), "two".into()];
        newest.images = BTreeMap::from([("app".into(), "sha256:two".into())]);
        let older = entry(1, Some(1));
        for entry in [&older, &newest, &older] {
            db.add_deployment("web", entry).unwrap();
        }
        let history = db.deployments("web").unwrap();
        assert_eq!(history.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["2", "1"]);
        assert!(history[0].has_logs && !history[1].has_logs && history[0].logs.is_empty());
        assert_eq!(db.deployment_logs("web", "2").unwrap().as_deref(), Some("one\ntwo"));
        assert_eq!(db.retained_images().unwrap().into_iter().collect::<Vec<_>>(), ["sha256:two"]);

        let mut pruned = history[0].clone();
        pruned.release = None;
        db.retain_deployments("web", &[pruned]).unwrap();
        let history = db.deployments("web").unwrap();
        assert_eq!(history.len(), 1);
        assert!(history[0].release.is_none() && history[0].has_logs);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn labels_inherited_from_a_base_image_are_not_the_apps() {
        let labels = |source: &str, version: &str| {
            BTreeMap::from([
                ("org.opencontainers.image.source".to_string(), format!("https://github.com/{source}")),
                ("org.opencontainers.image.version".to_string(), version.to_string()),
                ("org.opencontainers.image.revision".to_string(), "a".repeat(40)),
            ])
        };
        let own = ImageInfo::from_labels("ghcr.io/mag1cfall/api:latest", &labels("Mag1cFall/API", "v0.4.2"));
        assert_eq!((own.version.as_deref(), own.source.unwrap().repo.as_str()), (Some("v0.4.2"), "Mag1cFall/API"));
        let branch = ImageInfo::from_labels("ghcr.io/me/web:latest", &labels("me/web", "main"));
        assert!(branch.version.is_none() && branch.revision.is_some());
        for image in ["me/frontend:latest", "frontend:latest"] {
            let base = ImageInfo::from_labels(image, &labels("nginx/docker-nginx", "1.31.7"));
            assert!(base.version.is_none() && base.revision.is_none() && base.source.is_none());
        }
    }

    #[test]
    fn existing_state_loads_without_deployment_history() {
        let state: crate::ctx::State = serde_json::from_value(json!({
            "apps": { "demo": { "current": {
                "rev": "previous",
                "dir": "/builds/demo/previous",
                "compose": "/builds/demo/previous/src/compose.yaml",
                "at": 123
            } } }
        }))
        .unwrap();
        let app = &state.apps["demo"];
        assert_eq!(app.current.as_ref().unwrap().rev, "previous");
        assert!(app.retry.is_none());
        assert!(app.pending_deployment.is_none());
        assert!(!app.rollback_hold);
    }
}
