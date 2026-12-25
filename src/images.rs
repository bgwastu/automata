//! Keeping images with a moving tag current, such as `:latest`, `:main` or `:stable`. A tag with a
//! number in it is a version someone chose. That and a digest are left alone.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::ctx::{Ctx, Outcome, Release, now_ms};
use crate::deploy::{compose, settled};
use crate::docker::{self, docker};
use crate::history::{self, Deployment, Kind};
use crate::registry;

/// How long a registry may fail to answer before Docker is asked to pull instead, and how often
/// after that. Docker may have a login that Automata cannot read.
const PULL_AFTER: Duration = Duration::from_secs(10 * 60);
const PULL_EVERY: Duration = Duration::from_secs(3600);

#[derive(Default)]
pub struct Watch {
    /// The newest digest that was already pulled and judged, by app and service.
    seen: HashMap<(String, String), String>,
    /// When to pull an app's images because their registry does not answer.
    pull_at: HashMap<String, Instant>,
}

impl Watch {
    /// Look at an app's images again, whatever was found before.
    pub fn forget(&mut self, app: &str) {
        self.seen.retain(|(name, _), _| name != app);
        self.pull_at.remove(app);
    }
}

/// Whether the image's tag moves: it is a name such as `latest`, written or implied, not a version.
pub fn follows(image: &str) -> bool {
    if image.contains('@') {
        return false;
    }
    let last = image.rsplit('/').next().unwrap_or(image);
    last.split_once(':').is_none_or(|(_, tag)| !tag.contains(|c: char| c.is_ascii_digit()))
}

/// A service whose followed image is newer than what it runs: service, image, old id, new id.
type Change = (String, String, String, String);

/// Pull the followed images of a release, and compare them with what its services run.
async fn changes(ctx: &Ctx, name: &str, release: &Release) -> Result<Vec<Change>> {
    let resolved: Value =
        serde_json::from_str(&docker::output(compose(name, release, &["config", "--format", "json"])?).await?)?;
    let images: BTreeMap<String, String> = resolved["services"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, def)| {
            def.get("build").is_none() && !matches!(def["pull_policy"].as_str(), Some("never" | "build"))
        })
        .filter_map(|(svc, def)| Some((svc.clone(), def.get("image")?.as_str()?.to_string())))
        .filter(|(_, image)| follows(image))
        .collect();
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let pull: Vec<&str> = ["pull", "--quiet"].into_iter().chain(images.keys().map(String::as_str)).collect();
    docker::must(compose(name, release, &pull)?, |_| {}).await?;

    let running = running_images(name).await?;
    let bad = ctx.app(name, |s| s.bad_images.clone());
    let mut changed = vec![];
    for (svc, image) in &images {
        let local = docker::output(docker(["image", "inspect", "-f", "{{.Id}}", image])).await?.trim().to_string();
        let Some(old) = running.get(svc).filter(|old| **old != local) else { continue };
        if bad.get(svc) == Some(&local) {
            point_back(image, old).await;
        } else {
            changed.push((svc.clone(), image.clone(), old.clone(), local));
        }
    }
    Ok(changed)
}

fn followed(ctx: &Ctx, name: &str) -> Option<Release> {
    if ctx.restore_pending(name) {
        return None;
    }
    ctx.app(name, |s| if s.rollback_hold { None } else { s.current.clone() })
}

/// Make a tag mean the image that works again, so the next deploy does not start the other one.
async fn point_back(image: &str, works: &str) {
    if let Err(error) = docker::output(docker(["tag", works, image])).await {
        tracing::warn!("pointing {image} back to {works}: {error:#}");
    }
}

/// Whether a followed image of the app has a newer version. Asks only the registry unless it does.
pub async fn outdated(ctx: &Ctx, name: &str) -> Result<bool> {
    let Some(current) = followed(ctx, name) else { return Ok(false) };
    let entry = history::active(ctx, name);
    let images: Vec<(String, String)> = match &entry {
        Some(entry) if !entry.image_names.is_empty() => {
            entry.image_names.iter().filter(|(_, image)| follows(image)).map(|(s, i)| (s.clone(), i.clone())).collect()
        }
        // The deployment could not be recorded in full, so only Compose knows.
        _ => return Ok(!changes(ctx, name, &current).await?.is_empty()),
    };
    let asked = images.iter().map(|(_, image)| registry::digest(&ctx.http, image));
    let mut newer = Vec::new();
    let mut silent = None;
    for ((service, _), digest) in images.iter().zip(futures::future::join_all(asked).await) {
        let digest = match digest {
            Ok(digest) => digest,
            Err(error) => {
                silent = Some(error);
                continue;
            }
        };
        let refs = entry.as_ref().and_then(|entry| entry.image_refs.get(service));
        let running = refs.is_some_and(|refs| refs.iter().any(|r| r.ends_with(&format!("@{digest}"))));
        let key = (name.to_string(), service.clone());
        if !running && ctx.registry.lock().unwrap().seen.get(&key) != Some(&digest) {
            newer.push((key, digest));
        }
    }
    let pull = match silent {
        None => {
            ctx.registry.lock().unwrap().pull_at.remove(name);
            false
        }
        Some(error) => {
            tracing::debug!("{name}: {error:#}");
            let mut watch = ctx.registry.lock().unwrap();
            let at = watch.pull_at.entry(name.into()).or_insert_with(|| Instant::now() + PULL_AFTER);
            let due = *at <= Instant::now();
            if due {
                *at = Instant::now() + PULL_EVERY;
            }
            due
        }
    };
    if newer.is_empty() && !pull {
        return Ok(false);
    }
    let changed = !changes(ctx, name, &current).await?.is_empty();
    // Judged now, or by the update that follows. Either way it is not pulled every minute.
    ctx.registry.lock().unwrap().seen.extend(newer);
    Ok(changed)
}

/// Followed images of a release that are here in an older version, for a deploy to pull. Leaves out
/// those that already failed. A registry that does not answer must not stop a deploy.
pub async fn stale(ctx: &Ctx, name: &str, images: &[(&str, &str)]) -> Vec<String> {
    let bad = ctx.app(name, |s| s.bad_images.clone());
    let check = images.iter().filter(|(service, image)| follows(image) && !bad.contains_key(*service)).map(
        |(service, image)| async move {
            let newest = registry::digest(&ctx.http, image).await.ok()?;
            let have = docker(["image", "inspect", "-f", "{{json .RepoDigests}}", image]);
            let have = docker::output(have).await.ok()?;
            (!have.contains(&newest)).then(|| service.to_string())
        },
    );
    futures::future::join_all(check).await.into_iter().flatten().collect()
}

/// After a deploy did not stay up: its followed images may be why, so the next one uses those that
/// ran before. Once a deploy works, they are tried again on their own.
pub async fn suspect(ctx: &Ctx, name: &str, release: &Release, worked: &Deployment) {
    let config = match compose(name, release, &["config", "--format", "json"]) {
        Ok(command) => docker::output(command).await,
        Err(error) => Err(error),
    };
    let Some(resolved) = config.ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()) else { return };
    for (service, old) in &worked.images {
        let definition = &resolved["services"][service];
        let Some(image) = definition["image"].as_str().filter(|i| definition.get("build").is_none() && follows(i))
        else {
            continue;
        };
        // A different image altogether is a change someone made, not an update.
        if worked.image_names.get(service).map(String::as_str) != Some(image) {
            continue;
        }
        let Ok(new) = docker::output(docker(["image", "inspect", "-f", "{{.Id}}", image])).await else { continue };
        let new = new.trim().to_string();
        if new != *old {
            point_back(image, old).await;
            ctx.app(name, |s| s.bad_images.insert(service.clone(), new));
        }
    }
}

/// Recreate the services that have a newer followed image. If one fails to stay up on it, put the
/// old image back.
pub async fn update(ctx: &Ctx, name: &str) -> Result<()> {
    let Some(mut cur) = followed(ctx, name) else { return Ok(()) };
    history::seed(ctx, name, None).await;
    let changed = changes(ctx, name, &cur).await?;
    if changed.is_empty() {
        return Ok(());
    }

    ctx.log_clear(name);
    let mut entry = Deployment::from_release(Kind::ImageUpdate, &cur);
    entry.updated_services = changed.iter().map(|(service, ..)| service.clone()).collect();
    entry.image_names = changed.iter().map(|(service, image, ..)| (service.clone(), image.clone())).collect();
    let previous = history::active(ctx, name).filter(|d| d.release.is_some());
    let list: Vec<String> = changed.iter().map(|(svc, image, ..)| format!("{svc} ({image})")).collect();
    ctx.log(name, format!("new image for {}", list.join(", ")));
    let svcs: Vec<&str> = changed.iter().map(|(svc, ..)| svc.as_str()).collect();
    let up: Vec<&str> =
        ["up", "-d", "--wait", "--wait-timeout", "300", "--no-build"].into_iter().chain(svcs.iter().copied()).collect();
    if let Err(error) = history::begin(ctx, name, &entry).await {
        entry.error = Some(format!("{error:#}"));
        ctx.log(name, format!("failed: {error:#}"));
        history::finish(ctx, name, entry, None, true).await;
        return Err(error);
    }
    let result = async {
        crate::deploy::start(ctx, name, compose(name, &cur, &up)?).await?;
        settled(ctx, name).await
    }
    .await;

    let (outcome, current) = match result {
        Ok(()) => {
            cur.at = now_ms();
            history::capture(ctx, name, &mut entry, &cur).await;
            ctx.log(name, "updated");
            ctx.app(name, |s| {
                for (svc, ..) in &changed {
                    s.bad_images.remove(svc);
                }
            });
            (Outcome { at: now_ms(), ok: true, message: Some(format!("updated {}", svcs.join(", "))) }, Some(cur))
        }
        Err(e) => {
            let mut msg = format!("{e:#}");
            ctx.log(name, format!("failed: {msg}"));
            ctx.log(name, "putting the previous images back");
            let restored = if let Some(previous) = previous {
                history::start(ctx, name, &previous).await
            } else {
                async {
                    for (_, image, old, _) in &changed {
                        docker::output(docker(["tag", old.as_str(), image.as_str()])).await?;
                    }
                    crate::deploy::start(ctx, name, compose(name, &cur, &up)?).await
                }
                .await
            };
            if let Err(error) = restored {
                msg.push_str(&format!("\nRestoring the previous deployment failed: {error:#}"));
                ctx.log(name, format!("recovery failed: {error:#}"));
            }
            for (svc, image, old, new) in &changed {
                point_back(image, old).await;
                ctx.app(name, |s| s.bad_images.insert(svc.clone(), new.clone()));
            }
            entry.error = Some(msg.clone());
            (Outcome { at: now_ms(), ok: false, message: Some(msg) }, None)
        }
    };
    ctx.app(name, |s| s.images = Some(outcome));
    history::finish(ctx, name, entry, current, true).await;
    Ok(())
}

/// Image id each service's container runs, by service name.
async fn running_images(name: &str) -> Result<BTreeMap<String, String>> {
    let filter = format!("label=com.docker.compose.project={name}");
    let ids = docker::output(docker(["ps", "-q", "--filter", &filter])).await?;
    let ids: Vec<&str> = ids.split_whitespace().collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let format = r#"{{index .Config.Labels "com.docker.compose.service"}} {{.Image}}"#;
    let out = docker::output(docker(["inspect", "-f", format].into_iter().chain(ids))).await?;
    out.lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.split_once(' ').map(|(s, i)| (s.to_string(), i.to_string())).context("unexpected inspect output"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::follows;

    #[test]
    fn a_tag_with_a_number_is_a_choice() {
        for image in ["nginx", "nginx:latest", "ghcr.io/a/b:main", "memos:stable", "localhost:5000/app", "a2/b3"] {
            assert!(follows(image), "{image}");
        }
        for image in
            ["localhost:5000/app:1.2", "postgres:16-alpine", "a:v2", "nginx@sha256:abc", "nginx:latest@sha256:abc"]
        {
            assert!(!follows(image), "{image}");
        }
    }
}
