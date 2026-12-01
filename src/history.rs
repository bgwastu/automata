//! Deployment history and the local Compose files and images needed for rollback.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::{App, Domain};
use crate::ctx::{AppState, Ctx, Release, now_ms, write_private};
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
    pub error: Option<String>,
    pub logs: Vec<String>,
    /// Present while this attempt's Compose files and images are retained.
    pub release: Option<Release>,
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
            error: None,
            logs: Vec::new(),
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

pub fn can_rollback(state: &AppState, entry: &Deployment) -> bool {
    entry.release.is_some()
        && state.deployments.iter().any(|current| {
            Some(&current.id) == state.active_deployment.as_ref()
                && current.release.is_some()
                && !current.same_release(entry)
        })
}

pub fn active(ctx: &Ctx, name: &str) -> Option<Deployment> {
    ctx.app(name, |app| app.deployments.iter().find(|d| Some(&d.id) == app.active_deployment.as_ref()).cloned())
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
                docker::must(deploy::compose(&name, &prior, deploy::UP)?, log).await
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

/// Save the new active release and its history together before pruning old build folders.
pub async fn finish(ctx: &Ctx, name: &str, mut entry: Deployment, current: Option<Release>, with_logs: bool) {
    if with_logs {
        entry.logs = ctx.log_tail(name, LOG_BYTES);
    }
    let replaced = current.is_some();
    ctx.app(name, |app| {
        app.pending_deployment = None;
        if let Some(release) = current {
            app.current = Some(release);
            app.active_deployment = Some(entry.id.clone());
        }
        app.deployments.insert(0, entry);
        limit(&mut app.deployments, app.active_deployment.as_deref());
    });
    if ctx.save_state().await && replaced {
        prune_builds(ctx, name).await;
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

async fn prune_builds(ctx: &Ctx, name: &str) {
    let keep: BTreeSet<PathBuf> = ctx.app(name, |app| {
        app.current
            .iter()
            .chain(app.deployments.iter().filter_map(|d| d.release.as_ref()))
            .map(|r| r.dir.clone())
            .collect()
    });
    let Ok(mut dirs) = tokio::fs::read_dir(ctx.builds(name)).await else { return };
    while let Ok(Some(dir)) = dirs.next_entry().await {
        if !keep.contains(&dir.path()) {
            let _ = tokio::fs::remove_dir_all(dir.path()).await;
        }
    }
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
    let output =
        docker::output(docker(["image", "inspect", "-f", "{{.Id}} {{json .RepoDigests}}"].into_iter().chain(ids)))
            .await?;
    let mut refs = BTreeMap::new();
    for line in output.lines() {
        let (id, json) = line.split_once(' ').context("unexpected Docker image inspect output")?;
        let mut digests = serde_json::from_str::<Option<Vec<String>>>(json)?.unwrap_or_default();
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

/// Docker's image prune also keeps images referenced by stopped containers.
pub async fn prune_guards(ctx: &Ctx) -> Result<()> {
    let keep = ctx.state(|s| {
        s.apps
            .values()
            .flat_map(|app| &app.deployments)
            .filter(|d| d.release.is_some())
            .flat_map(|d| d.images.values().cloned())
            .collect::<BTreeSet<_>>()
    });
    let guards = docker::output(docker(["ps", "-aq", "--filter", &format!("label={IMAGE_GUARD}")])).await?;
    for guard in guards.split_whitespace() {
        let image = docker::output(docker(["container", "inspect", "-f", "{{.Image}}", guard])).await?;
        if !keep.contains(image.trim()) {
            docker::output(docker(["container", "rm", "-v", guard])).await?;
        }
    }
    Ok(())
}

pub async fn start(ctx: &Ctx, name: &str, entry: &Deployment) -> Result<()> {
    let release = entry.release.as_ref().context("this release is no longer retained")?;
    pin_images(&entry.images).await?;
    let services = entry
        .images
        .iter()
        .map(|(service, image)| {
            Ok((service.clone(), json!({ "image": format!("automata-retained:{}", image_key(image)?) })))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let file = release.dir.join("rollback.json");
    write_private(&file, &serde_json::to_vec(&json!({ "services": services }))?).await?;
    let args = ["up", "-d", "--no-build", "--pull", "never", "--wait", "--wait-timeout", "300", "--remove-orphans"];
    let result = match deploy::compose_with(name, release, Some(&file), &args) {
        Ok(command) => docker::must(command, |l| ctx.log(name, l)).await,
        Err(error) => Err(error),
    };
    let _ = tokio::fs::remove_file(file).await;
    result?;
    deploy::settled(ctx, name).await?;
    if service_images(name).await? != entry.images {
        bail!("running images do not match the saved deployment");
    }
    Ok(())
}

pub async fn rollback(ctx: &Ctx, name: &str, id: &str) -> Result<()> {
    let previous =
        active(ctx, name).filter(|d| d.release.is_some()).context("the current deployment cannot be restored")?;
    let selected = ctx
        .app(name, |app| app.deployments.iter().find(|d| d.id == id && d.release.is_some()).cloned())
        .context("this release is no longer retained")?;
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
            entry.image_refs = selected.image_refs;
            entry.release = Some(current.clone());
            ctx.app(name, |app| {
                app.rollback_hold = true;
                app.failed = None;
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
            encrypted_environment: false,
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
        let state = AppState { active_deployment: Some("0".into()), deployments, ..Default::default() };
        assert!(!can_rollback(&state, &state.deployments[2]));
        assert!(can_rollback(&state, &state.deployments[1]));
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
        assert!(app.deployments.is_empty());
        assert!(app.pending_deployment.is_none());
        assert!(!app.rollback_hold);
    }
}
