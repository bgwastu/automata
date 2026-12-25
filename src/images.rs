//! Keeping `:latest` images current. Any other tag or a digest is a pin and is left alone.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::ctx::{Ctx, Outcome, Release, now_ms};
use crate::deploy::{compose, settled};
use crate::docker::{self, docker};
use crate::history::{self, Deployment, Kind};

/// True when `image` follows the latest tag, written or implied.
pub fn is_latest(image: &str) -> bool {
    if image.contains('@') {
        return false;
    }
    let last = image.rsplit('/').next().unwrap_or(image);
    last.split_once(':').is_none_or(|(_, tag)| tag == "latest")
}

/// A service whose `:latest` image is newer than what it runs: service, image, old id, new id.
type Change = (String, String, String, String);

/// Pull the `:latest` images of a release, and compare them with what its services run.
async fn changes(ctx: &Ctx, name: &str, release: &Release) -> Result<Vec<Change>> {
    let resolved: Value =
        serde_json::from_str(&docker::output(compose(name, release, &["config", "--format", "json"])?).await?)?;
    let images: BTreeMap<String, String> = resolved["services"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, def)| def.get("build").is_none())
        .filter_map(|(svc, def)| Some((svc.clone(), def.get("image")?.as_str()?.to_string())))
        .filter(|(_, image)| is_latest(image))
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
        if let Some(old) = running.get(svc).filter(|old| **old != local)
            && bad.get(svc) != Some(&local)
        {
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

/// Whether any `:latest` image of the app has a newer version.
pub async fn outdated(ctx: &Ctx, name: &str) -> Result<bool> {
    match followed(ctx, name) {
        Some(current) => Ok(!changes(ctx, name, &current).await?.is_empty()),
        None => Ok(false),
    }
}

/// Recreate the services that have a new `:latest` image. If one fails to stay up on it, put the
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
            ctx.app(name, |s| {
                for (svc, _, _, new) in &changed {
                    s.bad_images.insert(svc.clone(), new.clone());
                }
            });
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
    use super::is_latest;

    #[test]
    fn latest_detection() {
        assert!(is_latest("nginx"));
        assert!(is_latest("nginx:latest"));
        assert!(is_latest("ghcr.io/a/b:latest"));
        assert!(is_latest("localhost:5000/app"));
        assert!(!is_latest("localhost:5000/app:1.2"));
        assert!(!is_latest("nginx:1.27"));
        assert!(!is_latest("nginx@sha256:abc"));
    }
}
