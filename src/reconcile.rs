//! Making the host match the infra repo.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::{self, App, Config};
use crate::ctx::{AppliedInfra, Ctx, now_ms};
use crate::deploy::{self, Target};
use crate::docker::{self, docker};
use crate::sched::Job;
use crate::tunnel::{self, Route};
use crate::{git, history, selfupdate};

pub const NETWORK: &str = "automata";
/// How often to check the infra repo and app branches.
const INTERVAL: Duration = Duration::from_secs(30);

pub async fn run(ctx: Arc<Ctx>) {
    restore_last_config(&ctx).await;
    loop {
        let (request, retry, approval) = {
            let mut infra = ctx.infra.lock().unwrap();
            infra.syncing = true;
            (infra.requested, infra.requested > infra.completed, infra.approval.take())
        };
        ctx.changed();
        if retry {
            ctx.state(|s| s.apps.values_mut().for_each(|a| a.failed = None));
        }
        let applied = once(&ctx, approval.as_deref()).await;
        let at = now_ms();
        let commit = ctx.infra.lock().unwrap().commit.clone();
        let changed = applied
            && ctx.state(|s| {
                if s.infra_applied.as_ref().is_some_and(|a| a.commit == commit) {
                    return false;
                }
                s.infra_applied = Some(AppliedInfra { commit, at });
                true
            });
        if changed {
            ctx.save().await;
        }
        {
            let mut infra = ctx.infra.lock().unwrap();
            infra.syncing = false;
            infra.result = Some(applied);
            infra.completed = request;
            infra.synced_at = Some(at);
        }
        ctx.changed();
        tokio::select! {
            _ = ctx.wake.notified() => {}
            _ = tokio::time::sleep(INTERVAL) => {}
        }
    }
}

#[derive(Serialize)]
pub struct Preview {
    id: String,
    commit: Option<String>,
    changes: Vec<Change>,
    pub review_required: bool,
    pub access_blocked: bool,
    access_has_work: bool,
    access: Vec<crate::access::AccessPreview>,
}

#[derive(Serialize)]
struct Change {
    operation: &'static str,
    subject: String,
    detail: String,
}

struct Plan {
    config: Arc<Config>,
    previous: Option<Arc<Config>>,
    routes: Vec<Route>,
    targets: BTreeMap<String, Result<Target, String>>,
    gone: Vec<String>,
    preview: Preview,
    access: crate::access::managed::Plan,
}

async fn restore_last_config(ctx: &Ctx) {
    let applied = ctx.state(|s| s.infra_applied.as_ref().and_then(|a| a.commit.clone()));
    if let Some(commit) = applied.filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()))
        && let dir = ctx.data().join("infra").join(&commit)
        && dir.join(".automata-ok").is_file()
        && let Ok(Ok(config)) = tokio::task::spawn_blocking(move || config::load(&dir)).await
    {
        let config = Arc::new(config);
        *ctx.config.write().unwrap() = Some(config.clone());
        crate::access::refresh(ctx, &config).await;
    }
}

pub async fn preview(ctx: &Ctx) -> Result<Preview> {
    let _lock = ctx.plan_gate.try_lock().context("Sync is running. Try preview again when it finishes.")?;
    Ok(plan(ctx).await?.preview)
}

async fn plan(ctx: &Ctx) -> Result<Plan> {
    let previous = ctx.config();
    let (dir, commit) = sync_infra(ctx).await?;
    let config = Arc::new(tokio::task::spawn_blocking(move || config::load(&dir)).await??);
    let routes = routes(ctx, &config, previous.as_deref());
    let mut targets = BTreeMap::new();
    let mut changes = Vec::new();
    let mut review_required = false;
    for app in &config.apps {
        let target = target(ctx, app, commit.clone()).await.map_err(|e| format!("{e:#}"));
        let (current, held) = ctx.state(|s| {
            s.apps
                .get(&app.name)
                .map(|a| (a.current.as_ref().map(|d| d.rev.clone()), a.rollback_hold))
                .unwrap_or_default()
        });
        match &target {
            Ok(t) if current.as_ref() != Some(&t.rev) => changes.push(Change {
                operation: if held { "held" } else { "deploy" },
                subject: app.name.clone(),
                detail: t.rev.clone(),
            }),
            Err(e) => changes.push(Change { operation: "error", subject: app.name.clone(), detail: e.clone() }),
            _ => {}
        }
        targets.insert(app.name.clone(), target);
    }
    for (name, error) in &config.invalid {
        changes.push(Change { operation: "error", subject: name.clone(), detail: error.clone() });
    }
    let wanted: BTreeSet<_> = config.apps.iter().map(|app| app.name.as_str()).collect();
    let gone = ctx.state(|s| {
        s.apps
            .iter()
            .filter(|(name, _)| !wanted.contains(name.as_str()) && !config.invalid.contains_key(*name))
            .map(|(name, app)| (name.clone(), app.current.is_some()))
            .collect::<Vec<_>>()
    });
    for (name, live) in &gone {
        if *live {
            review_required = true;
            changes.push(Change {
                operation: "remove_app",
                subject: name.clone(),
                detail: "Stop and remove app containers".into(),
            });
        }
    }
    let previous_routes = match ctx.state(|s| (s.route_specs.clone(), s.routes.is_some())) {
        (Some(routes), _) => routes,
        (None, true) => tunnel::current_routes(ctx, previous.as_deref().unwrap_or(&config)).await?,
        (None, false) => Vec::new(),
    };
    review_required |= append_route_changes(&mut changes, &previous_routes, &routes);
    let mut access = crate::access::managed::plan(ctx, &config, &routes).await;
    let id = hex::encode(Sha256::digest(serde_json::to_vec(&(&commit, &changes, review_required))?));
    let preview = Preview {
        id,
        commit,
        changes,
        review_required,
        access_blocked: access.blocked,
        access_has_work: access.has_work(),
        access: std::mem::take(&mut access.previews),
    };
    Ok(Plan {
        config,
        previous,
        routes,
        targets,
        gone: gone.into_iter().map(|(name, _)| name).collect(),
        preview,
        access,
    })
}

fn append_route_changes(changes: &mut Vec<Change>, old: &[Route], new: &[Route]) -> bool {
    let old: BTreeMap<_, _> = old.iter().map(|r| (r.hostname.as_str(), r)).collect();
    let new: BTreeMap<_, _> = new.iter().map(|r| (r.hostname.as_str(), r)).collect();
    for (host, route) in &new {
        let operation = match old.get(host) {
            Some(old) if *old == *route => continue,
            Some(_) => "change_route",
            None => "add_route",
        };
        changes.push(Change { operation, subject: (*host).into(), detail: route.service.clone() });
    }
    let mut removed = false;
    for host in old.keys().filter(|host| !new.contains_key(*host)) {
        removed = true;
        changes.push(Change {
            operation: "remove_route",
            subject: (*host).into(),
            detail: "Stop serving this hostname".into(),
        });
    }
    removed
}

async fn once(ctx: &Ctx, approval: Option<&str>) -> bool {
    let _lock = ctx.plan_gate.lock().await;
    let Plan { config, previous, routes, mut targets, gone, mut preview, mut access } = match plan(ctx).await {
        Ok(plan) => plan,
        Err(error) => {
            ctx.infra.lock().unwrap().error = Some(format!("{error:#}"));
            if let Some(config) = ctx.config() {
                crate::access::managed::repair_last(ctx, &config).await;
                hold_unverified_access(ctx, &config).await;
            }
            return false;
        }
    };
    access.previews = std::mem::take(&mut preview.access);
    let needs_review = preview.review_required && approval != Some(preview.id.as_str());
    {
        let mut infra = ctx.infra.lock().unwrap();
        infra.error = None;
        infra.commit = preview.commit.clone();
        infra.review_required = needs_review;
        infra.access_blocked = preview.access_blocked;
    }
    use crate::access::managed::Phase;
    let phase = if needs_review || preview.access_blocked { Phase::RepairsOnly } else { Phase::BeforeRoutes };
    let result = access.apply(ctx, &config, phase).await;
    access.publish(ctx, result.as_ref().err().map(|error| format!("{error:#}")));
    if let Err(error) = result {
        ctx.infra.lock().unwrap().error = Some(format!("{error:#}"));
    }
    if needs_review || preview.access_blocked || ctx.infra.lock().unwrap().error.is_some() {
        hold_unverified_access(ctx, previous.as_deref().unwrap_or(&config)).await;
    }
    if needs_review || preview.access_blocked || ctx.infra.lock().unwrap().error.is_some() {
        // Local checkouts may lack a previous on-disk infra commit.
        if previous.is_none() {
            *ctx.config.write().unwrap() = Some(config.clone());
            crate::access::refresh(ctx, &config).await;
        }
        return false;
    }
    *ctx.config.write().unwrap() = Some(config.clone());
    let mut applied = true;
    let gateway = match docker::ensure_network(NETWORK).await {
        Ok(g) => g,
        Err(e) => {
            ctx.infra.lock().unwrap().error = Some(format!("docker network: {e:#}"));
            return false;
        }
    };
    let tunnel = async {
        if routes.is_empty() && ctx.state(|s| s.tunnel.is_none()) {
            return Ok(());
        }
        let api = tunnel::Api::new(ctx, &config)?;
        tunnel::ensure(ctx, &api, &config, &gateway).await?;
        tunnel::sync(ctx, &api, &routes).await
    };
    let tunnel_error = tunnel.await.err().map(|e| format!("{e:#}"));
    if tunnel_error.is_none()
        && let Err(error) = access.apply(ctx, &config, Phase::AfterRoutes).await
    {
        ctx.infra.lock().unwrap().error = Some(format!("{error:#}"));
        access.publish(ctx, Some(format!("{error:#}")));
        applied = false;
    }
    applied &= tunnel_error.is_none() && config.invalid.is_empty();
    *ctx.tunnel_error.lock().unwrap() = tunnel_error;
    crate::access::refresh(ctx, &config).await;
    ctx.scheduler.set(jobs(&config));
    ctx.changed();

    for app in &config.apps {
        let target = match targets.remove(&app.name).expect("resolved plan target") {
            Ok(t) => {
                ctx.problems.lock().unwrap().remove(&app.name);
                t
            }
            Err(e) => {
                applied = false;
                ctx.problems.lock().unwrap().insert(app.name.clone(), e);
                continue;
            }
        };
        let (rev, failed, held, needs_history) = ctx.app(&app.name, |s| {
            (
                s.current.as_ref().map(|c| c.rev.clone()),
                s.failed.clone(),
                s.rollback_hold,
                s.active_deployment.is_none(),
            )
        });
        if rev.as_ref() == Some(&target.rev) {
            if needs_history && ctx.busy(&app.name).is_none() {
                ctx.try_queue(&app.name, "recording deployment", history::seed(ctx, &app.name, Some(&app.domains)))
                    .await;
            }
            continue;
        }
        if held || failed.as_ref() == Some(&target.rev) || ctx.busy(&app.name).is_some() {
            applied = false;
            continue;
        }
        ctx.try_queue(&app.name, "deploy", deploy::deploy(ctx, app, &target)).await;
        applied &= ctx.app(&app.name, |s| s.current.as_ref().is_some_and(|r| r.rev == target.rev));
    }

    for name in gone {
        match ctx.try_queue(&name, "remove", deploy::remove(ctx, &name)).await {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                applied = false;
                tracing::error!("removing {name}: {e:#}");
            }
            None => applied = false,
        }
    }
    let last = ctx.state(|s| s.infra_applied.as_ref().and_then(|a| a.commit.clone()));
    prune_infra(ctx, preview.commit.as_deref(), last.as_deref()).await;
    applied
}

async fn hold_unverified_access(ctx: &Ctx, config: &Config) {
    if let Err(error) = crate::access::managed::hold_unverified_routes(ctx, config).await {
        tracing::warn!("could not verify or pause Access routes: {error:#}");
    }
}

async fn prune_infra(ctx: &Ctx, current: Option<&str>, last: Option<&str>) {
    let Some(current) = current else { return };
    let root = ctx.data().join("infra");
    let Ok(mut entries) = tokio::fs::read_dir(root).await else { return };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let file = entry.file_name();
        let name = file.to_string_lossy();
        if name != current && Some(name.as_ref()) != last {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
}

/// Fetch the infra repo, or use it in place when it is a local folder.
async fn sync_infra(ctx: &Ctx) -> Result<(PathBuf, Option<String>)> {
    let spec = &ctx.env.infra;
    if spec.starts_with('/') || spec.starts_with('.') {
        return Ok((PathBuf::from(spec), None));
    }
    let (repo, branch) = spec.split_once('#').unwrap_or((spec, "main"));
    let commit = git::head(ctx, repo, branch).await?;
    let root = ctx.data().join("infra");
    let dir = root.join(&commit);
    if !tokio::fs::try_exists(dir.join(".automata-ok")).await? {
        git::download(ctx, repo, &commit, &dir).await.context("infra repo")?;
        tokio::fs::write(dir.join(".automata-ok"), "").await?;
    }
    Ok((dir, Some(commit)))
}

/// What should be running: the infra folder's hash, plus the source commit when the app has one.
async fn target(ctx: &Ctx, app: &App, infra: Option<String>) -> Result<Target> {
    let Some(source) = &app.source else {
        return Ok(Target { rev: app.hash[..12].into(), commit: None, infra });
    };
    let commit = match &source.commit {
        Some(c) => c.clone(),
        None => git::head(ctx, &source.github, &source.branch).await?,
    };
    Ok(Target { rev: format!("{}-{}", &commit[..7], &app.hash[..7]), commit: Some(commit), infra })
}

fn routes(ctx: &Ctx, config: &Config, previous: Option<&Config>) -> Vec<Route> {
    // The dashboard domain goes to Automata itself.
    let automata = format!("http://automata-host:{}", ctx.env.port);
    let mut out: Vec<Route> = config
        .dashboard
        .domain
        .iter()
        .map(|d| Route { hostname: d.clone(), service: automata.clone(), dns: true })
        .collect();
    let mut append = |name: &str, domains: Vec<config::Domain>| {
        for d in domains {
            let alias = config::alias(name, d.service.as_deref());
            out.push(Route { hostname: d.host, service: format!("http://{alias}:{}", d.port), dns: true });
        }
    };
    // Invalid apps keep their running routes even if the previous config also fails to load.
    for name in config.invalid.keys() {
        let domains = ctx
            .app(name, |s| s.current.as_ref().and_then(|r| r.domains.clone()))
            .or_else(|| previous?.apps.iter().find(|app| &app.name == name).map(|app| history::domains(ctx, app)));
        append(name, domains.unwrap_or_default());
    }
    for app in &config.apps {
        append(&app.name, history::domains(ctx, app));
    }
    let mut seen = BTreeSet::new();
    out.retain(|route| seen.insert(route.hostname.clone()));
    // Cloudflare matches ingress rules in order, so wildcards go after exact names.
    out.sort_by_key(|r| r.hostname.starts_with("*."));
    out
}

fn jobs(config: &Config) -> Vec<(Job, String)> {
    let mut jobs = vec![(Job::Images, config.image_check.clone()), (Job::SelfUpdate, "17 */6 * * *".into())];
    if let Some(c) = &config.cleanup {
        jobs.push((Job::Cleanup, c.clone()));
    }
    for app in &config.apps {
        if let Some(b) = &app.backup {
            jobs.push((Job::Backup(app.name.clone()), b.schedule.clone()));
        }
    }
    jobs
}

/// Dashboards refresh when containers start, stop or change health.
pub async fn watch_docker(ctx: Arc<Ctx>) {
    loop {
        let cmd = docker([
            "events",
            "--filter",
            "label=automata.app",
            "--filter",
            "type=container",
            "--format",
            "{{.Status}}",
        ]);
        let _ = docker::run(cmd, |_| ctx.changed()).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Run a scheduled job.
pub async fn job(ctx: &Ctx, job: Job) {
    let Some(config) = ctx.config() else { return };
    match job {
        Job::Backup(name) => {
            let (Some(repo), Some(app)) = (&config.backup, config.apps.iter().find(|a| a.name == name)) else { return };
            if ctx.app(&name, |s| s.current.is_some() && s.pending_restore.is_none()) {
                ctx.queue(&name, "backup", crate::backup::backup(ctx, repo, app)).await;
            }
        }
        Job::Images => {
            for app in &config.apps {
                if ctx.app(&app.name, |s| s.current.is_none()) || ctx.busy(&app.name).is_some() {
                    continue;
                }
                let res = ctx.queue(&app.name, "image check", crate::images::update(ctx, &app.name)).await;
                if let Err(e) = res {
                    let outcome = crate::ctx::Outcome { at: now_ms(), ok: false, message: Some(format!("{e:#}")) };
                    ctx.app(&app.name, |s| s.images = Some(outcome));
                    ctx.save().await;
                }
            }
        }
        Job::SelfUpdate => selfupdate::run(ctx).await,
        Job::Cleanup => {
            ctx.queue("automata", "cleanup", crate::docker::cleanup(ctx)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_app_keeps_the_running_route_after_restart() {
        let path = std::env::temp_dir().join(format!("automata-invalid-route-test-{}", std::process::id()));
        let ctx = Ctx::new(config::Env {
            data: path.clone(),
            infra: ".".into(),
            github_token: None,
            port: 8080,
            release_repo: String::new(),
        })
        .unwrap();
        let mut config = config::load_checked(&path, false).unwrap();
        assert!(routes(&ctx, &config, None).is_empty());
        config.invalid.insert("web".into(), "missing API_KEY".into());
        ctx.app("web", |app| {
            app.current = Some(crate::ctx::Release {
                rev: "deployed".into(),
                commit: None,
                infra: None,
                dir: path.clone(),
                compose: path.join("compose.yaml"),
                at: 0,
                domains: Some(vec![config::Domain {
                    host: "app.example.org".into(),
                    port: 3000,
                    service: Some("web".into()),
                }]),
            });
        });
        assert_eq!(
            routes(&ctx, &config, None),
            [Route { hostname: "app.example.org".into(), service: "http://web.web:3000".into(), dns: true }]
        );
        drop(ctx);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn live_app_removal_waits_for_approval() {
        let path = std::env::temp_dir().join(format!("automata-removal-test-{}", std::process::id()));
        let ctx = Ctx::new(config::Env {
            data: path.join("state"),
            infra: path.display().to_string(),
            github_token: None,
            port: 8080,
            release_repo: String::new(),
        })
        .unwrap();
        *ctx.config.write().unwrap() = Some(Arc::new(config::load_checked(&path, false).unwrap()));
        ctx.app("web", |app| {
            app.current = Some(crate::ctx::Release {
                rev: "deployed".into(),
                commit: None,
                infra: None,
                dir: path.clone(),
                compose: path.join("compose.yaml"),
                at: 0,
                domains: None,
            });
        });
        let pending = preview(&ctx).await.unwrap();
        assert!(pending.review_required);
        assert!(pending.changes.iter().any(|change| change.operation == "remove_app" && change.subject == "web"));
        assert!(!once(&ctx, None).await);
        assert!(ctx.infra.lock().unwrap().review_required);
        assert!(ctx.app("web", |app| app.current.is_some()));
        drop(ctx);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn only_removed_hostnames_require_review() {
        let route =
            |host: &str, port| Route { hostname: host.into(), service: format!("http://service:{port}"), dns: true };
        let old = [route("app.example.org", 3000)];
        let mut changes = Vec::new();
        assert!(!append_route_changes(&mut changes, &old, &old));
        assert!(changes.is_empty());
        let new = [route("app.example.org", 3001), route("extra.example.org", 3000)];
        assert!(!append_route_changes(&mut changes, &old, &new));
        assert_eq!(changes.iter().map(|c| c.operation).collect::<Vec<_>>(), ["change_route", "add_route"]);
        changes.clear();
        assert!(append_route_changes(&mut changes, &new, &old));
        assert!(changes.iter().any(|c| c.operation == "remove_route" && c.subject == "extra.example.org"));
    }
}
