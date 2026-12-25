//! Building and starting apps with Docker Compose.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use tokio::process::Command;

use crate::config::{App, Environment};
use crate::ctx::{Ctx, Release, Retry, now_ms, write_private};
use crate::docker::{self, docker};
use crate::git;
use crate::history::{self, Deployment, Kind};

#[derive(Debug, Clone)]
pub struct Target {
    pub rev: String,
    pub commit: Option<String>,
    pub source: Option<crate::commits::Repository>,
    /// Infra repo commit the app's folder was read from. Not part of the rev: an infra change
    /// elsewhere in the repo does not redeploy this app.
    pub infra: Option<String>,
}

pub const UP: &[&str] = &["up", "-d", "--build", "--wait", "--wait-timeout", "300", "--remove-orphans"];
/// `UP` for a release whose images are already here, so switching to it needs no network.
pub const SWITCH: &[&str] =
    &["up", "-d", "--no-build", "--pull", "never", "--wait", "--wait-timeout", "300", "--remove-orphans"];
/// Waits before retrying a deploy that failed to fetch or build.
pub const RETRY_MINUTES: [i64; 3] = [2, 10, 30];

/// A `docker compose` command for a release, with the app's secrets in its environment
/// for `${VAR}` interpolation and nothing else from Automata's environment.
pub fn compose(name: &str, r: &Release, args: &[&str]) -> Result<Command> {
    compose_with(name, r, None, args)
}

pub fn compose_with(name: &str, r: &Release, extra: Option<&Path>, args: &[&str]) -> Result<Command> {
    let bytes = std::fs::read(r.dir.join("environment.json")).context("reading release environment")?;
    let variables = serde_json::from_slice::<Environment>(&bytes).context("invalid release environment")?.resolve()?;
    let mut files = vec!["-f".into(), r.compose.display().to_string()];
    let overlay = r.dir.join("compose.override.yaml");
    if overlay.is_file() {
        files.extend(["-f".into(), overlay.display().to_string()]);
    }
    if r.dir.join("override.json").exists() {
        files.extend(["-f".into(), r.dir.join("override.json").display().to_string()]);
    }
    if let Some(extra) = extra {
        files.extend(["-f".into(), extra.display().to_string()]);
    }
    let mut cmd = docker(
        ["compose", "-p", name].into_iter().map(String::from).chain(files).chain(args.iter().map(|a| a.to_string())),
    );
    cmd.env_clear();
    for k in ["PATH", "HOME", "DOCKER_HOST", "DOCKER_CONFIG", "DOCKER_CERT_PATH", "DOCKER_TLS_VERIFY"] {
        if let Ok(v) = std::env::var(k) {
            cmd.env(k, v);
        }
    }
    cmd.envs(variables);
    Ok(cmd)
}

pub async fn deploy(ctx: &Ctx, app: &App, target: &Target) {
    let name = &app.name;
    if ctx.app(name, |s| s.rollback_hold) {
        return;
    }
    ctx.log_clear(name);
    history::seed(ctx, name, None).await;
    let mut entry = Deployment::new(Kind::Deploy, target);
    let dir = ctx.builds(name).join(format!("{}-{}", target.rev, entry.id));
    let current = ctx.app(name, |s| s.current.clone());
    let prior = history::active(ctx, name).filter(|d| d.release.is_some());
    let mut touched = false;
    let mut attempted = None;
    let result = async {
        ctx.log(name, format!("deploying {}", target.rev));
        let release = prepare(ctx, app, target, &dir, false).await?;
        // Fetch everything first: a registry or network failure then leaves the app running.
        fetch(ctx, name, &release).await?;
        let mut pending = entry.clone();
        pending.release = Some(release.clone());
        history::begin(ctx, name, &pending).await?;
        touched = true;
        attempted = Some(release.clone());
        start(ctx, name, compose(name, &release, SWITCH)?).await?;
        settled(ctx, name).await?;
        Ok::<_, anyhow::Error>(release)
    }
    .await;

    match result {
        Ok(mut release) => {
            release.at = now_ms();
            history::capture(ctx, name, &mut entry, &release).await;
            ctx.app(name, |s| {
                s.failed = None;
                s.retry = None;
                s.error = None;
                s.bad_images.clear();
            });
            ctx.registry.lock().unwrap().forget(name);
            ctx.log(name, "deployed");
            history::finish(ctx, name, entry, Some(release), true).await;
        }
        Err(e) => {
            let mut message = format!("{e:#}");
            ctx.log(name, format!("failed: {message}"));
            if let Some(cur) = current.filter(|_| touched) {
                ctx.log(name, format!("restoring {}", cur.rev));
                let restored = match prior {
                    Some(prior) => {
                        if let Some(release) = &attempted {
                            crate::images::suspect(ctx, name, release, &prior).await;
                        }
                        history::start(ctx, name, &prior).await
                    }
                    None => match compose(name, &cur, UP) {
                        Ok(cmd) => start(ctx, name, cmd).await,
                        Err(error) => Err(error),
                    },
                };
                if let Err(error) = restored {
                    message.push_str(&format!("\nRestoring the previous deployment failed: {error:#}"));
                    ctx.log(name, format!("recovery failed: {error:#}"));
                }
            }
            entry.error = Some(message.clone());
            // Once the containers changed the release itself is at fault, and retrying it would
            // only interrupt the app again.
            let retry = ctx.app(name, |s| {
                let again = s.failed.as_ref() == Some(&target.rev);
                let attempts = s.retry.as_ref().filter(|_| again).map_or(0, |r| r.attempts) + 1;
                let delay = RETRY_MINUTES.get(attempts as usize - 1).filter(|_| !touched);
                s.retry = (!touched).then(|| Retry { attempts, at: delay.map(|m| now_ms() + m * 60_000) });
                s.failed = Some(target.rev.clone());
                s.error = Some(message);
                delay.copied()
            });
            if let Some(minutes) = retry {
                ctx.log(name, format!("retrying in {minutes} minutes"));
            }
            history::finish(ctx, name, entry, None, true).await;
        }
    }
}

/// Build the release's images and pull the ones it needs: those that are absent, those whose
/// `pull_policy` is `always`, and those with a moving tag that has moved.
async fn fetch(ctx: &Ctx, name: &str, release: &Release) -> Result<()> {
    docker::must(compose(name, release, &["build"])?, |l| ctx.log(name, l)).await?;
    let resolved: Value =
        serde_json::from_str(&docker::output(compose(name, release, &["config", "--format", "json"])?).await?)?;
    let mut pull = Vec::new();
    let mut here = Vec::new();
    for (service, definition) in resolved["services"].as_object().into_iter().flatten() {
        let Some(image) = definition["image"].as_str() else { continue };
        let policy = definition["pull_policy"].as_str().unwrap_or_default();
        if definition.get("build").is_some() || matches!(policy, "never" | "build") {
            continue;
        }
        if policy == "always" || docker::output(docker(["image", "inspect", "-f", "{{.Id}}", image])).await.is_err() {
            pull.push(service.as_str());
        } else {
            here.push((service.as_str(), image));
        }
    }
    // Taking the newest version now saves a second restart when the image check finds it.
    let stale = crate::images::stale(ctx, name, &here).await;
    pull.extend(stale.iter().map(String::as_str));
    if pull.is_empty() {
        return Ok(());
    }
    let args: Vec<&str> = std::iter::once("pull").chain(pull).collect();
    docker::must(compose(name, release, &args)?, |l| ctx.log(name, l)).await
}

/// Fetch the source into the build folder and write the Compose override and secrets next to it.
///
/// Compose errors can repeat interpolated values, so they are only shown when `check` filled the
/// secrets with placeholders.
pub(crate) async fn prepare(ctx: &Ctx, app: &App, target: &Target, dir: &Path, show_errors: bool) -> Result<Release> {
    let explain = |error: anyhow::Error, summary: &str| match show_errors {
        true => error.context(summary.to_string()),
        false => anyhow::anyhow!("{summary}"),
    };
    let src = dir.join("src");
    tokio::fs::create_dir_all(dir).await?;
    for d in [ctx.data().join("builds"), ctx.builds(&app.name), dir.to_path_buf()] {
        tokio::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).await?;
    }
    let context = match (&app.source, &target.commit) {
        (Some(source), Some(commit)) => {
            ctx.log(&app.name, format!("downloading {}@{}", source.github, &commit[..7]));
            git::download(ctx, &source.github, commit, &src).await?;
            let context = normalize(&src.join(&source.path));
            if !context.starts_with(&src) {
                bail!("source.path leaves the repository");
            }
            context
        }
        _ => {
            let (from, to) = (app.dir.clone(), src.clone());
            tokio::task::spawn_blocking(move || copy_dir(&from, &to)).await??;
            src
        }
    };

    let (file, generated) = compose_file(&context, app).await?;
    let overlay = app.dir.join("compose.override.yaml");
    if overlay.is_file() {
        anyhow::ensure!(!generated, "compose.override.yaml requires an authored compose file");
        tokio::fs::copy(overlay, dir.join("compose.override.yaml")).await?;
    }
    let order = service_order(&file)?;
    let release = Release {
        rev: target.rev.clone(),
        commit: target.commit.clone(),
        source: target.source.clone(),
        infra: target.infra.clone(),
        dir: dir.into(),
        compose: file,
        at: now_ms(),
        domains: Some(app.domains.clone()),
    };

    // Let Compose resolve includes, extends and interpolation, then add our settings on top.
    write_private(&dir.join("environment.json"), &serde_json::to_vec(&app.env)?).await?;
    let _ = tokio::fs::remove_file(dir.join("override.json")).await;
    let resolved: Value = serde_json::from_str(
        &docker::output(compose(&app.name, &release, &["config", "--format", "json"])?).await.map_err(|e| {
            explain(e, "Compose configuration could not be resolved; check syntax and required variables")
        })?,
    )?;
    let services = resolved["services"].as_object().context("compose file has no services")?;
    let main = order.into_iter().find(|s| services.contains_key(s)).context("compose file has no services")?;
    let mut routed = std::collections::BTreeSet::new();
    let names = services.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
    for d in &app.domains {
        let svc = d.service.as_deref().unwrap_or(&main);
        if d.service.is_none() && services.len() > 1 {
            bail!("route {}: write service:{}, naming one of {names}", d.host, d.port);
        }
        if !services.contains_key(svc) {
            bail!("route {}: service \"{svc}\" is not in the compose file, which has {names}", d.host);
        }
        routed.insert(svc.to_string());
    }
    if let Some(service) = app.backup.as_ref().and_then(|b| b.hook.as_ref()).map(|hook| &hook.service) {
        anyhow::ensure!(services.contains_key(service), "backup hook service {service:?} is not in the compose file");
    }
    for job in &app.jobs {
        let (name, service) = (&job.name, &job.service);
        if service.is_empty() {
            anyhow::ensure!(services.len() == 1, "jobs.{name}: write service:, naming one of {names}");
        } else {
            anyhow::ensure!(
                services.contains_key(service),
                "jobs.{name}: service {service:?} is not in the compose file, which has {names}"
            );
        }
    }
    if !generated {
        for key in unused(app, &context) {
            ctx.log(&app.name, format!("warning: {key} is set but no Compose file mentions it"));
        }
    }
    // Authored Compose files map variables themselves; generated ones get them all.
    let injected = if generated {
        app.env.keys().map(|key| (key.clone(), json!(format!("${{{key}?required}}")))).collect()
    } else {
        Map::new()
    };
    let o = override_for(&app.name, services, &main, &injected, &routed);
    write_private(&dir.join("override.json"), &serde_json::to_vec_pretty(&o)?).await?;
    // Validate the same merged project that will reach Docker. Interpolated
    // values can appear in CLI errors, so this check never forwards stderr.
    docker::output(compose(&app.name, &release, &["config", "--quiet"])?)
        .await
        .map_err(|e| explain(e, "merged Compose project is invalid; check the Compose overrides"))?;
    Ok(release)
}

/// Variables that never reach the app, because nothing in its Compose files mentions them.
pub(crate) fn unused<'a>(app: &'a App, context: &Path) -> Vec<&'a String> {
    let mut text = std::fs::read_to_string(app.dir.join("compose.override.yaml")).unwrap_or_default();
    // Compose files can include others, so read every YAML and .env file near them.
    for entry in walkdir::WalkDir::new(context).max_depth(4).into_iter().filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy();
        let relevant = name.ends_with(".yml") || name.ends_with(".yaml") || name.starts_with(".env");
        if relevant && name != "automata.yml" && entry.metadata().is_ok_and(|m| m.len() < 1 << 20) {
            text.push('\n');
            text.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
        }
    }
    let words: std::collections::HashSet<&str> = text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').collect();
    app.env.keys().filter(|key| !words.contains(key.as_str())).collect()
}

/// Docker waits twice as long after each crash, so this many take about 25 seconds.
const CRASHES: u64 = if cfg!(test) { 5 } else { 8 };
const SETTLE: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 10 });

/// `up --wait` only waits for "running" when a service has no healthcheck, so a crash loop
/// passes. Give containers a few seconds, then fail if any restarted, are unhealthy or exited non-zero.
pub async fn settled(ctx: &Ctx, name: &str) -> Result<()> {
    ctx.log(name, "checking containers stay up");
    let before = restarts(name).await?;
    tokio::time::sleep(SETTLE).await;
    let after = restarts(name).await?;
    let bad: Vec<_> = docker::containers()
        .await?
        .into_iter()
        .filter(|c| c.app == name)
        .filter(|c| {
            c.state == "restarting"
                || after.get(&c.id) > before.get(&c.id).or(Some(&0))
                || c.health.as_deref() == Some("unhealthy")
                || (c.status.starts_with("Exited (") && !c.status.starts_with("Exited (0)"))
        })
        .collect();
    if bad.is_empty() { Ok(()) } else { Err(failing(&bad).await) }
}

/// Run a Compose `up --wait`, and stop waiting once a container is in a crash loop. Compose itself
/// can take one between two crashes for starting, and wait out its whole limit.
pub async fn start(ctx: &Ctx, name: &str, up: Command) -> Result<()> {
    let before = restarts(name).await?;
    let looping = async {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let Ok(now) = restarts(name).await else { continue };
            let bad = |id: &str| now.get(id).is_some_and(|count| *count >= before.get(id).unwrap_or(&0) + CRASHES);
            let containers = docker::containers().await.unwrap_or_default();
            let bad: Vec<_> = containers.into_iter().filter(|c| c.app == name && bad(&c.id)).collect();
            if !bad.is_empty() {
                return failing(&bad).await;
            }
        }
    };
    tokio::select! {
        result = docker::must(up, |line| ctx.log(name, line)) => result,
        error = looping => Err(error),
    }
}

/// Name the services that do not stay up, with the end of the first one's output.
async fn failing(bad: &[docker::Container]) -> anyhow::Error {
    let logs =
        docker::run(docker(["logs", "--tail", "15", &bad[0].id]), |_| {}).await.map_or(String::new(), |o| o.tail);
    let names: Vec<_> = bad.iter().map(|c| c.service.as_str()).collect();
    let logs = if logs.trim().is_empty() { String::new() } else { format!("\n{}", logs.trim()) };
    anyhow::anyhow!("{} keeps failing after start{logs}", names.join(", "))
}

/// Restart count of each of the app's containers, by short id.
async fn restarts(name: &str) -> Result<BTreeMap<String, u64>> {
    let filter = format!("label=com.docker.compose.project={name}");
    let ids = docker::output(docker(["ps", "-aq", "--filter", &filter])).await?;
    let ids: Vec<&str> = ids.split_whitespace().collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let out = docker::output(docker(["inspect", "-f", "{{.Id}} {{.RestartCount}}"].into_iter().chain(ids))).await?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let (id, n) = l.split_once(' ')?;
            Some((id.get(..12)?.to_string(), n.parse().ok()?))
        })
        .collect())
}

pub async fn restart(ctx: &Ctx, name: &str) -> Result<()> {
    let cur = ctx.app(name, |s| s.current.clone()).context("not deployed")?;
    if history::repair(ctx, name, true).await? {
        return Ok(());
    }
    ctx.log_clear(name);
    docker::must(compose(name, &cur, &["restart"])?, |l| ctx.log(name, l)).await
}

/// Stop and delete an app's containers. Volumes stay, so re-adding the app brings its data back.
pub async fn remove(ctx: &Ctx, name: &str) -> Result<()> {
    if let Some(cur) = ctx.state(|s| s.apps.get(name).and_then(|a| a.current.clone())) {
        docker::must(compose(name, &cur, &["down", "--remove-orphans"])?, |_| {}).await?;
    }
    ctx.operations.delete_deployments(name)?;
    let _ = tokio::fs::remove_dir_all(ctx.builds(name)).await;
    ctx.state(|s| s.apps.remove(name));
    ctx.save().await;
    Ok(())
}

async fn compose_file(dir: &Path, app: &App) -> Result<(PathBuf, bool)> {
    if let Some(image) = &app.image {
        let file = dir.join("automata.compose.json");
        tokio::fs::write(&file, image_compose(image, &app.volumes).to_string()).await?;
        return Ok((file, true));
    }
    for f in crate::config::COMPOSE_FILES {
        if tokio::fs::try_exists(dir.join(f)).await? {
            return Ok((dir.join(f), false));
        }
    }
    if !tokio::fs::try_exists(dir.join("Dockerfile")).await? {
        bail!("no compose.yaml or Dockerfile found");
    }
    let file = dir.join("automata.compose.json");
    let generated =
        json!({ "services": { "app": { "build": ".", "volumes": ["data:/data"] } }, "volumes": { "data": {} } });
    tokio::fs::write(&file, generated.to_string()).await?;
    Ok((file, true))
}

/// A one-service compose file for `image:` apps. Named volumes are declared so Compose creates them
/// as `<app>_<name>`, which is what backups look for.
fn image_compose(image: &str, volumes: &[String]) -> Value {
    let named: Map<String, Value> = volumes
        .iter()
        .filter_map(|v| v.split(':').next())
        .filter(|from| !from.starts_with(['/', '.', '~']))
        .map(|from| (from.to_string(), json!({})))
        .collect();
    let mut svc = json!({ "image": image });
    if !volumes.is_empty() {
        svc["volumes"] = json!(volumes);
    }
    let mut out = json!({ "services": { "app": svc } });
    if !named.is_empty() {
        out["volumes"] = Value::Object(named);
    }
    out
}

/// Service names in file order. `compose config` sorts them, and the first one is the default main service.
fn service_order(file: &Path) -> Result<Vec<String>> {
    let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&std::fs::read_to_string(file)?)?;
    Ok(doc
        .get("services")
        .and_then(|s| s.as_mapping())
        .map(|m| m.keys().filter_map(|k| k.as_str().map(String::from)).collect())
        .unwrap_or_default())
}

/// What Automata adds to every app's compose file. The main service and every service a route
/// points at join the shared network, where cloudflared and Automata reach them by alias.
fn override_for(
    name: &str,
    services: &Map<String, Value>,
    main: &str,
    injected: &Map<String, Value>,
    routed: &std::collections::BTreeSet<String>,
) -> Value {
    let mut out = Map::new();
    for (svc, def) in services {
        let mut o = json!({ "labels": { "automata.app": name } });
        if def.get("restart").is_none() {
            o["restart"] = json!("unless-stopped");
        }
        if def.get("logging").is_none() {
            o["logging"] = json!({ "driver": "json-file", "options": { "max-size": "10m", "max-file": "3" } });
        }
        if svc == main && !injected.is_empty() {
            o["environment"] = json!(injected);
        }
        if (svc == main || routed.contains(svc)) && def.get("network_mode").is_none() {
            let mut nets: Map<String, Value> = def
                .get("networks")
                .and_then(|n| n.as_object())
                .map(|n| n.keys().map(|k| (k.clone(), json!({}))).collect())
                .unwrap_or_else(|| Map::from_iter([("default".into(), json!({}))]));
            let mut aliases = vec![crate::config::alias(name, Some(svc))];
            if svc == main {
                aliases.insert(0, name.to_string());
            }
            nets.insert("automata".into(), json!({ "aliases": aliases }));
            o["networks"] = Value::Object(nets);
        }
        out.insert(svc.clone(), o);
    }
    json!({ "services": out, "networks": { "automata": { "external": true, "name": "automata" } } })
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    if to.exists() {
        std::fs::remove_dir_all(to)?;
    }
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(".env") {
            continue;
        }
        let dest = to.join(entry.path().strip_prefix(from)?);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&dest)?;
        } else {
            std::fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(())
}

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod image_tests {
    use super::{image_compose, override_for};

    #[test]
    fn routed_services_join_the_network() {
        let services =
            json!({ "web": {}, "api": { "networks": { "back": null } }, "db": {}, "host": { "network_mode": "host" } });
        let routed = ["api".to_string(), "host".to_string()].into();
        let secrets = json!({"K": "${K?required}"});
        let o = override_for("shop", services.as_object().unwrap(), "web", secrets.as_object().unwrap(), &routed);
        let s = &o["services"];
        assert_eq!(s["web"]["networks"]["automata"]["aliases"], json!(["shop", "web.shop"]));
        assert_eq!(s["web"]["environment"], json!({ "K": "${K?required}" }));
        assert_eq!(s["api"]["networks"], json!({ "back": {}, "automata": { "aliases": ["api.shop"] } }));
        assert!(s["api"].get("environment").is_none());
        assert!(s["db"].get("networks").is_none());
        assert!(s["host"].get("networks").is_none());
        assert_eq!(s["db"]["labels"]["automata.app"], "shop");
    }
    use serde_json::json;

    #[test]
    fn generated_compose() {
        assert_eq!(image_compose("nginx", &[]), json!({ "services": { "app": { "image": "nginx" } } }));
        let vols = ["data:/app/data".to_string(), "/srv/x:/x:ro".to_string()];
        assert_eq!(
            image_compose("ghcr.io/a/b:latest", &vols),
            json!({
                "services": { "app": { "image": "ghcr.io/a/b:latest", "volumes": ["data:/app/data", "/srv/x:/x:ro"] } },
                "volumes": { "data": {} },
            })
        );
    }
}
