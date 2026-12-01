//! Making the host match the infra repo.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};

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
        let (request, retry) = {
            let mut infra = ctx.infra.lock().unwrap();
            infra.syncing = true;
            (infra.requested, infra.requested > infra.completed)
        };
        ctx.changed();
        if retry {
            if let Err(error) = ctx.operations.mark_sync_operations_running(request) {
                tracing::error!("recording sync operation start: {error:#}");
            }
            ctx.state(|s| s.apps.values_mut().for_each(|a| a.failed = None));
        }
        let applied = once(&ctx).await;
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
        if retry {
            let message = if applied {
                "infra sync applied".to_string()
            } else {
                ctx.infra
                    .lock()
                    .unwrap()
                    .error
                    .clone()
                    .unwrap_or_else(|| "infra sync did not fully apply; see app state".into())
            };
            if let Err(error) = ctx.operations.finish_sync_operations(request, applied, &message) {
                tracing::error!("recording sync operation: {error:#}");
            }
        }
        ctx.changed();
        tokio::select! {
            _ = ctx.wake.notified() => {}
            _ = tokio::time::sleep(INTERVAL) => {}
        }
    }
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

async fn desired_config(ctx: &Ctx) -> Result<(Arc<Config>, Option<String>)> {
    let (dir, commit) = sync_infra(ctx).await?;
    let config = Arc::new(tokio::task::spawn_blocking(move || config::load(&dir)).await??);
    Ok((config, commit))
}

async fn once(ctx: &Ctx) -> bool {
    let previous = ctx.config();
    let (config, commit) = match desired_config(ctx).await {
        Ok(desired) => desired,
        Err(error) => {
            ctx.infra.lock().unwrap().error = Some(format!("{error:#}"));
            if let Some(config) = ctx.config() {
                crate::access::managed::repair_last(ctx, &config).await;
                hold_unverified_access(ctx, &config).await;
            }
            return false;
        }
    };
    let routes = routes(ctx, &config, previous.as_deref());
    let access = crate::access::managed::plan(ctx, &config, &routes).await;
    let access_blocked = access.blocked();
    {
        let mut infra = ctx.infra.lock().unwrap();
        infra.error = None;
        infra.commit = commit.clone();
        infra.access_blocked = access_blocked;
    }
    use crate::access::managed::Phase;
    let phase = if access_blocked { Phase::RepairsOnly } else { Phase::BeforeRoutes };
    let result = access.apply(ctx, &config, phase).await;
    access.publish(ctx, result.as_ref().err().map(|error| format!("{error:#}")));
    if let Err(error) = result {
        ctx.infra.lock().unwrap().error = Some(format!("{error:#}"));
    }
    if access_blocked || ctx.infra.lock().unwrap().error.is_some() {
        hold_unverified_access(ctx, previous.as_deref().unwrap_or(&config)).await;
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
    let tunnel_synced = tunnel_error.is_none();
    if tunnel_synced && let Err(error) = access.apply(ctx, &config, Phase::AfterRoutes).await {
        ctx.infra.lock().unwrap().error = Some(format!("{error:#}"));
        access.publish(ctx, Some(format!("{error:#}")));
        applied = false;
    }
    applied &= tunnel_synced && config.invalid.is_empty();
    *ctx.tunnel_error.lock().unwrap() = tunnel_error;
    crate::access::refresh(ctx, &config).await;
    ctx.scheduler.set(jobs(&config));
    ctx.changed();

    for app in &config.apps {
        let target = match target(ctx, app, commit.clone()).await {
            Ok(t) => {
                ctx.problems.lock().unwrap().remove(&app.name);
                t
            }
            Err(e) => {
                applied = false;
                ctx.problems.lock().unwrap().insert(app.name.clone(), format!("{e:#}"));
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
        } else if held || failed.as_ref() == Some(&target.rev) || ctx.busy(&app.name).is_some() {
            applied = false;
            continue;
        } else {
            ctx.try_queue(&app.name, "deploy", deploy::deploy(ctx, app, &target)).await;
            if !ctx.app(&app.name, |s| s.current.as_ref().is_some_and(|r| r.rev == target.rev)) {
                applied = false;
                continue;
            }
        }
        if let Err(error) = ctx.operations.reconcile_jobs(&app.name, app.jobs.as_deref()) {
            applied = false;
            ctx.problems.lock().unwrap().insert(app.name.clone(), format!("syncing jobs: {error:#}"));
        }
    }

    if tunnel_synced {
        let wanted: BTreeSet<_> = config.apps.iter().map(|app| app.name.as_str()).collect();
        let gone: Vec<_> = ctx.state(|s| {
            s.apps
                .keys()
                .filter(|name| !wanted.contains(name.as_str()) && !config.invalid.contains_key(*name))
                .cloned()
                .collect()
        });
        for name in gone {
            let remove = async {
                ctx.operations.reconcile_jobs(&name, None)?;
                deploy::remove(ctx, &name).await
            };
            match ctx.try_queue(&name, "remove", remove).await {
                Some(Ok(())) => {}
                Some(Err(e)) => {
                    applied = false;
                    tracing::error!("removing {name}: {e:#}");
                }
                None => applied = false,
            }
        }
    }
    let last = ctx.state(|s| s.infra_applied.as_ref().and_then(|a| a.commit.clone()));
    prune_infra(ctx, commit.as_deref(), last.as_deref()).await;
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
pub(crate) async fn target(ctx: &Ctx, app: &App, infra: Option<String>) -> Result<Target> {
    let Some(source) = &app.source else {
        return Ok(Target { rev: app.hash[..12].into(), commit: None, source: None, infra });
    };
    let commit = match &source.commit {
        Some(c) => c.clone(),
        None => git::head(ctx, &source.github, &source.branch).await?,
    };
    Ok(Target {
        rev: format!("{}-{}", &commit[..7], &app.hash[..7]),
        commit: Some(commit),
        source: crate::commits::Repository::app(app),
        infra,
    })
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
                source: None,
                infra: None,
                dir: path.clone(),
                compose: path.join("compose.yaml"),
                at: 0,
                domains: Some(vec![config::Domain {
                    host: "app.example.org".into(),
                    port: 3000,
                    service: Some("web".into()),
                }]),
                encrypted_environment: false,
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
    async fn failed_config_scan_keeps_the_running_app() {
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
                source: None,
                infra: None,
                dir: path.clone(),
                compose: path.join("compose.yaml"),
                at: 0,
                domains: None,
                encrypted_environment: false,
            });
        });
        std::fs::write(path.join("apps"), "").unwrap();
        assert!(!once(&ctx).await);
        assert!(ctx.infra.lock().unwrap().error.as_deref().unwrap().contains("apps"));
        assert!(ctx.app("web", |app| app.current.is_some()));
        drop(ctx);
        std::fs::remove_dir_all(path).unwrap();
    }
}
