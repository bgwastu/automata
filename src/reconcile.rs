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
/// How often to compare the host with the infra repo in full.
const INTERVAL: Duration = Duration::from_secs(30);
/// How often to ask GitHub for new commits in between, which is one small request per branch.
const WATCH: Duration = Duration::from_secs(10);

/// Where one pass over the infra repo left the host.
#[derive(Debug, PartialEq)]
enum Pass {
    /// Deploys or removals are still running in the background.
    Pending,
    /// Nothing left to start; `true` when the host matches the repo.
    Done(bool),
}

pub async fn run(ctx: Arc<Ctx>) {
    restore_last_config(&ctx).await;
    // The last operator request whose failed deploys were already cleared for another try.
    let mut retried = 0;
    let mut shown = String::new();
    loop {
        let (request, requested) = {
            let mut infra = ctx.infra.lock().unwrap();
            let requested = infra.requested > infra.completed;
            infra.syncing = requested;
            (infra.requested, requested)
        };
        if requested && request > retried {
            retried = request;
            ctx.changed();
            if let Err(error) = ctx.operations.mark_sync_operations_running(request) {
                tracing::error!("recording sync operation start: {error:#}");
            }
            ctx.repairs.lock().unwrap().clear();
            *ctx.routes_checked.lock().unwrap() = None;
            ctx.state(|s| {
                for app in s.apps.values_mut() {
                    app.failed = None;
                    app.retry = None;
                }
            });
        }
        let pass = once(&ctx).await;
        let at = now_ms();
        ctx.infra.lock().unwrap().synced_at = Some(at);
        if let Pass::Done(applied) = pass {
            finish_pass(&ctx, request, requested, applied, at).await;
        }
        // Most passes find nothing new, and dashboards need not reload for those.
        let now = visible(&ctx);
        if now != shown {
            shown = now;
            ctx.changed();
        }
        tokio::select! {
            _ = ctx.wake.notified() => {}
            _ = tokio::time::sleep(INTERVAL) => {}
        }
    }
}

/// Start a pass as soon as a watched branch moves.
pub async fn watch_commits(ctx: Arc<Ctx>) {
    loop {
        tokio::time::sleep(WATCH).await;
        let mut branches = BTreeSet::new();
        if !local(&ctx.env.infra) {
            let (repo, branch) = ctx.env.infra.split_once('#').unwrap_or((&ctx.env.infra, "main"));
            branches.insert((repo.to_string(), branch.to_string()));
        }
        for app in ctx.config().iter().flat_map(|c| &c.apps) {
            if let Some(source) = app.source.as_ref().filter(|s| s.commit.is_none()) {
                branches.insert((source.github.clone(), source.branch.clone()));
            }
        }
        let asked = branches.iter().map(|(repo, branch)| git::head(&ctx, repo, branch));
        let heads = futures::future::join_all(asked).await;
        let mut moved = false;
        {
            let mut known = ctx.heads.lock().unwrap();
            for ((repo, branch), head) in branches.iter().zip(heads) {
                // The next full pass reports a branch that cannot be read.
                let Ok(head) = head else { continue };
                let before = known.insert(format!("{repo}#{branch}"), head.clone());
                moved |= before.is_some_and(|before| before != head);
            }
        }
        if moved {
            ctx.reconcile();
        }
    }
}

/// What a pass can change on the dashboard, besides the saved state.
fn visible(ctx: &Ctx) -> String {
    let infra = ctx.infra.lock().unwrap().clone();
    let problems: std::collections::BTreeMap<_, _> = ctx.problems.lock().unwrap().clone().into_iter().collect();
    let access = ctx.access.management.lock().unwrap().problem.clone();
    let tunnel = ctx.tunnel_error.lock().unwrap().clone();
    let config = ctx.config();
    format!(
        "{:?} {:?} {:?} {} {} {problems:?} {access:?} {tunnel:?} {config:?}",
        infra.commit, infra.error, infra.result, infra.access_blocked, infra.syncing
    )
}

async fn finish_pass(ctx: &Ctx, request: u64, requested: bool, applied: bool, at: i64) {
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
    let message = {
        let mut infra = ctx.infra.lock().unwrap();
        infra.syncing = false;
        infra.result = Some(applied);
        infra.completed = request;
        match (applied, &infra.error) {
            (true, _) => "infra sync applied".to_string(),
            (false, Some(error)) => error.clone(),
            (false, None) => "infra sync did not fully apply; see app state".into(),
        }
    };
    if requested && let Err(error) = ctx.operations.finish_sync_operations(request, applied, &message) {
        tracing::error!("recording sync operation: {error:#}");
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

async fn once(ctx: &Arc<Ctx>) -> Pass {
    let previous = ctx.config();
    let (config, commit) = match desired_config(ctx).await {
        Ok(desired) => desired,
        Err(error) => {
            ctx.infra.lock().unwrap().error = Some(format!("{error:#}"));
            if let Some(config) = ctx.config() {
                crate::access::managed::repair_last(ctx, &config).await;
                hold_unverified_access(ctx, &config).await;
            }
            return Pass::Done(false);
        }
    };
    if let Err(error) = crate::secrets::save_keys(ctx.data()) {
        tracing::warn!("{error:#}");
    }
    let requested = {
        let infra = ctx.infra.lock().unwrap();
        infra.requested > infra.completed
    };
    let mut routes = routes(ctx, &config, previous.as_deref());
    let mut access = crate::access::managed::plan(ctx, &config, &routes).await;
    use crate::access::managed::Phase;
    let phase = if access.blocked() { Phase::RepairsOnly } else { Phase::BeforeRoutes };
    let result = access.apply(ctx, &config, phase).await;
    access.publish(ctx, None);
    let access_blocked = access.blocked();
    {
        let mut infra = ctx.infra.lock().unwrap();
        infra.error = result.err().filter(|_| access_blocked).map(|error| format!("{error:#}"));
        infra.commit = commit.clone();
        infra.access_blocked = access_blocked;
    }
    let held = access.held_apps().into_iter().map(|(app, why)| (app.to_string(), why)).collect::<Vec<_>>();
    if access_blocked || !held.is_empty() {
        hold_unverified_access(ctx, previous.as_deref().unwrap_or(&config)).await;
    }
    if access_blocked {
        // Local checkouts may lack a previous on-disk infra commit.
        if previous.is_none() {
            *ctx.config.write().unwrap() = Some(config.clone());
            crate::access::refresh(ctx, &config).await;
        }
        return Pass::Done(false);
    }
    // A hostname whose protection is in doubt stays as it is, or paused, or unpublished.
    let live = ctx.state(|s| s.route_specs.clone()).unwrap_or_default();
    routes = routes
        .into_iter()
        .filter_map(|route| match access.held(&route.hostname) {
            true => live.iter().find(|r| r.hostname == route.hostname).cloned(),
            false => Some(route),
        })
        .collect();
    *ctx.config.write().unwrap() = Some(config.clone());
    let mut applied = true;
    let gateway = match docker::ensure_network(NETWORK).await {
        Ok(g) => g,
        Err(e) => {
            ctx.infra.lock().unwrap().error = Some(format!("docker network: {e:#}"));
            return Pass::Done(false);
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
        access.publish(ctx, Some(format!("{error:#}")));
        applied = false;
    }
    applied &= tunnel_synced && config.invalid.is_empty();
    *ctx.tunnel_error.lock().unwrap() = tunnel_error;
    crate::access::refresh(ctx, &config).await;
    ctx.scheduler.set(jobs(ctx, &config));

    // An app that does not load has no other place to say why its hostname is held.
    for name in config.invalid.keys() {
        let mut problems = ctx.problems.lock().unwrap();
        match held.iter().find(|(app, _)| app == name) {
            Some((_, why)) => problems.insert(name.clone(), why.clone()),
            None => problems.remove(name),
        };
    }
    let containers = docker::containers().await.ok();
    let mut pending = false;
    // All at once, so one slow answer does not hold up the others.
    let targets = futures::future::join_all(config.apps.iter().map(|app| target(ctx, app, commit.clone()))).await;
    for (app, target) in config.apps.iter().zip(targets) {
        let held = held.iter().find(|(name, _)| *name == app.name).map(|(_, why)| why);
        let target = match target {
            Ok(t) => {
                let mut problems = ctx.problems.lock().unwrap();
                match held {
                    Some(why) => problems.insert(app.name.clone(), why.clone()),
                    None => problems.remove(&app.name),
                };
                t
            }
            Err(e) => {
                applied = false;
                ctx.problems.lock().unwrap().insert(app.name.clone(), format!("{e:#}"));
                continue;
            }
        };
        let now = now_ms();
        applied &= held.is_none();
        let (rev, waiting, needs_history, restoring) = ctx.app(&app.name, |s| {
            let gave_up =
                s.failed.as_ref() == Some(&target.rev) && s.retry.as_ref().and_then(|r| r.at).is_none_or(|at| at > now);
            (
                s.current.as_ref().map(|c| c.rev.clone()),
                gave_up || s.rollback_hold || s.pending_restore.is_some() || held.is_some(),
                s.active_deployment.is_none(),
                s.pending_restore.is_some(),
            )
        });
        let deployed = rev.is_some();
        let settled = rev.as_ref() == Some(&target.rev) || waiting;
        if rev.as_ref() == Some(&target.rev) {
            // The repo went back to what is running, so an earlier failed revision is moot.
            let recovered = ctx.app(&app.name, |s| {
                let failed = s.failed.take().is_some();
                if failed {
                    s.retry = None;
                    s.error = None;
                }
                failed
            });
            if recovered {
                ctx.save().await;
            }
            if needs_history {
                let domains = app.domains.clone();
                ctx.spawn(&app.name, "recording deployment", |ctx, name| async move {
                    history::seed(&ctx, &name, Some(&domains)).await;
                    true
                });
            }
        } else if waiting {
            applied = false;
        } else {
            pending = true;
            ctx.spawn(&app.name, "deploy", deploy_latest);
        }
        // Not done until the containers are back.
        pending |= ctx.busy_task(&app.name).is_some_and(|(task, _)| task.starts_with("repair"));
        // What runs must also match what was deployed, whatever happened to it on the host.
        if deployed
            && settled
            && !needs_history
            && !restoring
            && let Some(containers) = &containers
            && damaged(ctx, &app.name, containers, requested)
        {
            let due = ctx.repairs.lock().unwrap().get(&app.name).is_none_or(|r| r.at.is_some_and(|at| at <= now));
            if due {
                pending = true;
                ctx.spawn(&app.name, "repair", repair_app);
            } else {
                applied = false;
            }
        }
        // Job changes apply even while a deploy is failing or held, so a bad job can be paused.
        if ctx.app(&app.name, |s| s.current.is_some())
            && let Err(error) = ctx.operations.reconcile_jobs(&app.name, &app.jobs)
        {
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
            // A removal that already failed is retried, without holding the sync open.
            if ctx.problems.lock().unwrap().contains_key(&name) {
                applied = false;
            } else {
                pending = true;
            }
            ctx.spawn(&name, "remove", remove_app);
        }
    }
    // A queued deploy reads its files from the checkout that was current when it was queued.
    if !ctx.any_busy() {
        let last = ctx.state(|s| s.infra_applied.as_ref().and_then(|a| a.commit.clone()));
        prune_infra(ctx, commit.as_deref(), last.as_deref()).await;
    }
    if pending { Pass::Pending } else { Pass::Done(applied) }
}

/// Whether containers of the app are gone. Stopping an app by hand is respected until the next
/// `automata sync`.
fn damaged(ctx: &Ctx, name: &str, containers: &[docker::Container], requested: bool) -> bool {
    if ctx.busy(name).is_some() {
        return false;
    }
    let stopped = !containers.iter().any(|c| c.app == name && c.state == "running");
    (requested && stopped) || !history::missing(ctx, name, containers).is_empty()
}

const REPAIR_FAILED: &str = "Recreating missing containers failed: ";

async fn repair_app(ctx: Arc<Ctx>, name: String) -> bool {
    let requested = {
        let infra = ctx.infra.lock().unwrap();
        infra.requested > infra.completed
    };
    let result = history::repair(&ctx, &name, requested).await;
    match &result {
        Ok(false) => return true,
        Ok(true) => {
            tracing::warn!("{name}: containers were missing and are back");
            ctx.repairs.lock().unwrap().remove(&name);
            ctx.app(&name, |s| s.error = s.error.take().filter(|error| !error.starts_with(REPAIR_FAILED)));
        }
        Err(error) => {
            tracing::error!("{name}: recreating missing containers: {error:#}");
            ctx.log(&name, format!("failed: {error:#}"));
            let mut repairs = ctx.repairs.lock().unwrap();
            let attempts = repairs.get(&name).map_or(0, |r| r.attempts) + 1;
            let delay = deploy::RETRY_MINUTES.get(attempts as usize - 1).map(|minutes| now_ms() + minutes * 60_000);
            repairs.insert(name.clone(), crate::ctx::Retry { attempts, at: delay });
            ctx.app(&name, |s| s.error = Some(format!("{REPAIR_FAILED}{error:#}")));
        }
    }
    let outcome = crate::ctx::Outcome {
        at: now_ms(),
        ok: result.is_ok(),
        message: result.as_ref().err().map(|error| format!("{error:#}")),
    };
    crate::backup::record_activity(&ctx, &name, "repair", &outcome);
    ctx.save().await;
    result.is_ok()
}

/// Deploy what the config says now, which may be newer than when the deploy was queued.
async fn deploy_latest(ctx: Arc<Ctx>, name: String) -> bool {
    let Some(config) = ctx.config() else { return false };
    let Some(app) = config.apps.iter().find(|a| a.name == name) else { return true };
    let commit = ctx.infra.lock().unwrap().commit.clone();
    match target(&ctx, app, commit).await {
        Ok(target) => {
            if !ctx.app(&name, |s| s.current.as_ref().is_some_and(|r| r.rev == target.rev)) {
                deploy::deploy(&ctx, app, &target).await;
            }
            true
        }
        Err(error) => {
            ctx.problems.lock().unwrap().insert(name, format!("{error:#}"));
            false
        }
    }
}

async fn remove_app(ctx: Arc<Ctx>, name: String) -> bool {
    // The app may have come back while this waited its turn.
    let Some(config) = ctx.config() else { return false };
    if config.apps.iter().any(|a| a.name == name) || config.invalid.contains_key(&name) {
        return true;
    }
    let result = match ctx.operations.reconcile_jobs(&name, &[]) {
        Ok(()) => deploy::remove(&ctx, &name).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => {
            ctx.problems.lock().unwrap().remove(&name);
            true
        }
        Err(error) => {
            tracing::error!("removing {name}: {error:#}");
            ctx.problems.lock().unwrap().insert(name, format!("removing: {error:#}"));
            false
        }
    }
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

/// Whether the infra repo is a folder on this host.
fn local(spec: &str) -> bool {
    spec.starts_with(['/', '.'])
}

/// Fetch the infra repo, or use it in place when it is a local folder.
async fn sync_infra(ctx: &Ctx) -> Result<(PathBuf, Option<String>)> {
    let spec = &ctx.env.infra;
    if local(spec) {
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

/// What should be running: the app's settings and files, plus the source commit when it has one.
pub(crate) async fn target(ctx: &Ctx, app: &App, infra: Option<String>) -> Result<Target> {
    let (commit, source) = match &app.source {
        Some(source) => {
            let commit = match &source.commit {
                Some(c) => c.clone(),
                None => git::head(ctx, &source.github, &source.branch).await?,
            };
            (Some(commit), crate::commits::Repository::app(app))
        }
        None => (None, None),
    };
    Ok(Target { rev: revision(commit.as_deref(), &app.hash), commit, source, infra })
}

fn revision(commit: Option<&str>, hash: &str) -> String {
    match commit {
        Some(commit) => format!("{}-{}", &commit[..7], &hash[..7]),
        None => hash[..12].into(),
    }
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

fn jobs(ctx: &Ctx, config: &Config) -> Vec<(Job, String, bool)> {
    let mut jobs = vec![(Job::SelfUpdate, "17 */6 * * *".into(), false)];
    if let Some(c) = &config.image_check {
        jobs.push((Job::Images, c.clone(), false));
    }
    if let Some(c) = &config.cleanup {
        jobs.push((Job::Cleanup, c.clone(), false));
    }
    if let Some(c) = &config.test_restore {
        jobs.push((Job::TestRestore, c.clone(), false));
    }
    for app in &config.apps {
        if let Some(b) = &app.backup {
            // A backup that was due while Automata was not running is made up for at startup.
            let last = ctx.app(&app.name, |s| s.backup.as_ref().map(|last| last.at));
            let missed = last.and_then(|at| crate::sched::next_after(&b.schedule, at)).is_some_and(|at| at < now_ms());
            jobs.push((Job::Backup(app.name.clone()), b.schedule.clone(), missed));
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
            "{{.Action}}",
        ]);
        // Every health check runs a command in its container, which shows nothing new.
        let on_event = |action: &str| {
            if !action.starts_with("exec_") {
                ctx.changed();
            }
        };
        let _ = docker::run(cmd, on_event).await;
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
        Job::Images => check_images(ctx).await,
        Job::TestRestore => {
            let Some(repo) = &config.backup else { return };
            for app in config.apps.iter().filter(|app| app.backup.is_some()) {
                if ctx.app(&app.name, |s| s.backup.as_ref().is_some_and(|b| b.ok) && s.pending_restore.is_none()) {
                    ctx.queue(&app.name, "test restore", crate::backup::test_latest(ctx, repo, &app.name)).await;
                }
            }
        }
        Job::SelfUpdate => selfupdate::run(ctx).await,
        Job::Cleanup => {
            ctx.queue("automata", "cleanup", crate::docker::cleanup(ctx)).await;
        }
    }
}

/// Look for new versions of followed images. A check that is still running is enough.
pub async fn check_images(ctx: &Ctx) {
    use futures::StreamExt;
    let Ok(_only) = ctx.image_check.try_lock() else { return };
    let Some(config) = ctx.config() else { return };
    let names = config.apps.iter().map(|app| app.name.clone());
    let ready: Vec<String> = names.filter(|n| ctx.app(n, |s| s.current.is_some()) && ctx.busy(n).is_none()).collect();
    // Looking is quiet, and several at a time. Only an app with something new shows up as busy.
    let looked = futures::stream::iter(ready)
        .map(|name| async move {
            let looked = crate::images::outdated(ctx, &name).await;
            (name, looked)
        })
        .buffered(4)
        .collect::<Vec<_>>()
        .await;
    for (name, looked) in &looked {
        let result = match looked {
            Ok(true) => ctx.queue(name, "image update", crate::images::update(ctx, name)).await,
            Ok(false) => Ok(()),
            Err(error) => Err(anyhow::anyhow!("{error:#}")),
        };
        let outcome = crate::ctx::Outcome {
            at: now_ms(),
            ok: result.is_ok(),
            message: result.err().map(|error| format!("{error:#}")),
        };
        // A failed update has already said more than this check can.
        let news = ctx.app(name, |s| match &s.images {
            Some(last) if outcome.ok => !last.ok && s.bad_images.is_empty(),
            Some(last) => last.message != outcome.message,
            None => true,
        });
        if news {
            ctx.app(name, |s| s.images = Some(outcome));
            ctx.save().await;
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
        std::fs::write(path.join("automata.yml"), "tunnel: automata\n").unwrap();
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
        std::fs::write(path.join("automata.yml"), "tunnel: automata\n").unwrap();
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
            });
        });
        std::fs::write(path.join("apps"), "").unwrap();
        assert_eq!(once(&ctx).await, Pass::Done(false));
        assert!(ctx.infra.lock().unwrap().error.as_deref().unwrap().contains("apps"));
        assert!(ctx.app("web", |app| app.current.is_some()));
        drop(ctx);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    #[ignore = "runs a registry and deploys real containers"]
    async fn a_broken_image_is_replaced_and_does_not_block_later_deploys() {
        let id = std::process::id();
        let name = format!("automata-image-{id}");
        let root = std::env::temp_dir().join(&name);
        let app = root.join("apps").join(&name);
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(root.join("build")).unwrap();
        let store = format!("{name}-registry");
        let sh = async |args: &[&str]| docker::output(docker(args)).await.unwrap().trim().to_string();
        sh(&["run", "-d", "--name", &store, "-p", "127.0.0.1::5000", "registry:2"]).await;
        let address = sh(&["port", &store, "5000"]).await;
        let image = format!("{}/app:main", address.lines().next().unwrap());
        let publish = async |command: &str| {
            std::fs::write(
                root.join("build/Dockerfile"),
                format!("FROM alpine:3\nSTOPSIGNAL SIGKILL\nCMD {command}\n"),
            )
            .unwrap();
            let folder = root.join("build").display().to_string();
            sh(&["build", "-q", "-t", &image, &folder]).await;
            let mut tries = 0;
            while docker::output(docker(["push", "-q", &image])).await.is_err() {
                tries += 1;
                assert!(tries < 20, "the registry starts");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            // Only the registry has it, as on a server that did not build it.
            sh(&["rmi", &image]).await;
        };
        std::fs::write(root.join("automata.yml"), "dashboard: {auth: open}\n").unwrap();
        let configure = |value: &str| {
            std::fs::write(app.join("automata.yml"), format!("image: {image}\nenv: {{A: '{value}'}}\n")).unwrap();
        };
        share_network().await;
        let ctx = Ctx::new(config::Env {
            data: root.join("state"),
            infra: root.display().to_string(),
            github_token: None,
            port: 8080,
            release_repo: String::new(),
        })
        .unwrap();
        let runs = async |command: &str| {
            let filter = format!("label=com.docker.compose.project={name}");
            sh(&["ps", "--no-trunc", "--filter", &filter, "--format", "{{.Command}}"]).await.contains(command)
        };
        let kinds = || history::list(&ctx, &name).iter().map(|d| (d.kind, d.error.is_some())).collect::<Vec<_>>();
        let bad = || ctx.app(&name, |s| s.bad_images.len());

        let result = std::panic::AssertUnwindSafe(async {
            publish(r#"["sleep", "1001"]"#).await;
            configure("one");
            assert_eq!(settle(&ctx).await, Pass::Done(true), "{:?}", ctx.app(&name, |s| s.error.clone()));
            check_images(&ctx).await;
            assert_eq!(kinds().len(), 1, "nothing new");

            // A moving tag is followed, whatever it is called.
            publish(r#"["sleep", "1002"]"#).await;
            check_images(&ctx).await;
            assert!(runs("1002").await && matches!(kinds()[0], (history::Kind::ImageUpdate, false)));

            publish(r#"["false"]"#).await;
            check_images(&ctx).await;
            assert!(runs("1002").await && matches!(kinds()[0], (history::Kind::ImageUpdate, true)));
            assert_eq!(bad(), 1);
            check_images(&ctx).await;
            assert_eq!(kinds().len(), 3, "the broken image is not tried every minute");

            // An unrelated change deploys with the image that works. Only then is the other tried again.
            configure("two");
            assert_eq!(settle(&ctx).await, Pass::Done(true), "{:?}", ctx.app(&name, |s| s.error.clone()));
            assert!(runs("1002").await && matches!(kinds()[0], (history::Kind::Deploy, false)));

            // A deploy takes a newer image along, in one restart.
            publish(r#"["sleep", "1003"]"#).await;
            configure("three");
            assert_eq!(settle(&ctx).await, Pass::Done(true), "{:?}", ctx.app(&name, |s| s.error.clone()));
            assert!(runs("1003").await && matches!(kinds()[0], (history::Kind::Deploy, false)));

            // The newer image can also be why a deploy fails, which must not block the next one.
            publish(r#"["false"]"#).await;
            configure("four");
            assert_eq!(settle(&ctx).await, Pass::Done(false));
            assert!(runs("1003").await && bad() == 1);
            configure("five");
            assert_eq!(settle(&ctx).await, Pass::Done(true), "{:?}", ctx.app(&name, |s| s.error.clone()));
            assert!(runs("1003").await);
        });
        let result = futures::FutureExt::catch_unwind(result).await;

        let filter = format!("label=com.docker.compose.project={name}");
        let mut remove = vec!["rm".to_string(), "-f".into(), "-v".into(), store.clone()];
        remove.extend(sh(&["ps", "-aq", "--filter", &filter]).await.split_whitespace().map(String::from));
        let kept: BTreeSet<_> = history::list(&ctx, &name).into_iter().flat_map(|d| d.images.into_values()).collect();
        let keys: Vec<_> = kept.iter().map(|image| history::image_key(image).unwrap()).collect();
        remove.extend(keys.iter().map(|key| format!("automata-retained-{key}")));
        let _ = docker::output(docker(remove)).await;
        for image in keys.iter().map(|key| format!("automata-retained:{key}")).chain([image.clone()]) {
            let _ = docker::output(docker(["rmi", "-f", &image])).await;
        }
        let _ = docker::output(docker(["network", "rm", &format!("{name}_default")])).await;
        leave_network().await;
        let _ = std::fs::remove_dir_all(root);
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    /// How many tests use the shared network now, and whether it was there before them.
    static NETWORK_USERS: tokio::sync::Mutex<(usize, bool)> = tokio::sync::Mutex::const_new((0, false));

    async fn share_network() {
        let mut users = NETWORK_USERS.lock().await;
        if users.0 == 0 {
            users.1 = docker::output(docker(["network", "inspect", NETWORK])).await.is_ok();
        }
        users.0 += 1;
    }

    /// Only the last test removes the network: another one can be between two containers.
    async fn leave_network() {
        let mut users = NETWORK_USERS.lock().await;
        users.0 -= 1;
        if *users == (0, false) {
            let _ = docker::output(docker(["network", "rm", NETWORK])).await;
        }
    }

    /// Run passes until nothing is left in flight, as the service loop does.
    async fn settle(ctx: &Arc<Ctx>) -> Pass {
        loop {
            let pass = once(ctx).await;
            if pass != Pass::Pending {
                return pass;
            }
            tokio::time::timeout(Duration::from_secs(600), ctx.wake.notified()).await.expect("a task finishes");
        }
    }

    #[tokio::test]
    #[ignore = "deploys real containers"]
    async fn deploys_fails_safely_rolls_back_and_removes_an_app() {
        let name = format!("automata-e2e-{}", std::process::id());
        let root = std::env::temp_dir().join(&name);
        let app = root.join("apps").join(&name);
        std::fs::create_dir_all(app.join("config")).unwrap();
        std::fs::write(app.join("config/from-git"), "x").unwrap();
        std::fs::write(root.join("automata.yml"), "tunnel: automata\ndashboard: {auth: open}\n").unwrap();
        let host_dir = root.join("host-data");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::write(
            app.join("compose.yaml"),
            format!(
                "services:\n  app:\n    image: ${{IMAGE}}\n    init: true\n    \
                 command: [sh, -c, 'test \"$$MODE\" != broken && exec tail -f /dev/null']\n    \
                 environment: {{MODE: \"${{MODE}}\"}}\n    \
                 volumes: [data:/data, ./config:/config, '{}:/host']\nvolumes: {{data: {{}}}}\n",
                host_dir.display()
            ),
        )
        .unwrap();
        let configure = |image: &str, mode: &str, schedule: &str| {
            std::fs::write(
                app.join("automata.yml"),
                format!(
                    "env: {{IMAGE: '{image}', MODE: {mode}}}\n\
                     jobs: {{tidy: {{schedule: '{schedule}', command: echo tidied | cat}}}}\n"
                ),
            )
            .unwrap();
        };
        share_network().await;
        let ctx = Ctx::new(config::Env {
            data: root.join("state"),
            infra: root.display().to_string(),
            github_token: None,
            port: 8080,
            release_repo: String::new(),
        })
        .unwrap();
        let containers =
            || async { docker::containers().await.unwrap().into_iter().filter(|c| c.app == name).collect::<Vec<_>>() };
        let current = || ctx.app(&name, |s| s.current.as_ref().map(|c| c.rev.clone()));
        let mut images = BTreeSet::new();

        let result = std::panic::AssertUnwindSafe(async {
            configure("alpine:3", "one", "0 1 * * *");
            assert_eq!(settle(&ctx).await, Pass::Done(true), "{:?}", ctx.app(&name, |s| s.error.clone()));
            let first = current().unwrap();
            let first_entry = history::active(&ctx, &name).unwrap();
            assert_eq!(first_entry.image_names["app"], "alpine:3");
            images.extend(first_entry.images.values().cloned());

            // What a volume backup would miss is the host folder, not the files from Git.
            let volumes = docker::volumes(&name).await.unwrap();
            let missed = crate::backup::uncovered(&ctx, &name, &volumes).await.unwrap();
            assert_eq!(missed.len(), 1, "{missed:?}");
            assert!(missed[0].ends_with("host-data"), "{missed:?}");

            // A job runs in the deployed image.
            let job = serde_json::to_value(ctx.operations.jobs(&name).unwrap()).unwrap()[0]["id"].as_i64().unwrap();
            ctx.operations.enqueue(&name, job).unwrap();
            let run = ctx.operations.pending(false).unwrap().pop().unwrap();
            crate::jobs::execute(&ctx, run).await;
            let run = ctx.operations.runs(&name).unwrap().remove(0);
            assert_eq!(run.status, "succeeded", "{:?}", run.message);
            assert!(ctx.operations.logs(&name, run.id).unwrap().unwrap().contains("tidied"));

            // Changing only a job applies it without deploying.
            configure("alpine:3", "one", "0 2 * * *");
            assert_eq!(settle(&ctx).await, Pass::Done(true));
            assert_eq!(current().unwrap(), first);
            assert_eq!(history::list(&ctx, &name).len(), 1);

            // An image that cannot be pulled leaves the app running and is retried.
            let running = containers().await[0].id.clone();
            configure("automata.invalid/none:1", "one", "0 2 * * *");
            assert_eq!(settle(&ctx).await, Pass::Done(false));
            assert_eq!(containers().await[0].id, running, "the running container was not touched");
            assert!(ctx.app(&name, |s| s.retry.as_ref().is_some_and(|r| r.attempts == 1 && r.at.is_some())));
            assert_eq!(current().unwrap(), first);

            // A release that does not stay up is replaced by the previous one, and not retried. The
            // job change in the same config still applies.
            configure("alpine:3", "broken", "0 3 * * *");
            assert_eq!(settle(&ctx).await, Pass::Done(false));
            assert_eq!(current().unwrap(), first);
            assert!(ctx.app(&name, |s| s.failed.is_some() && s.retry.is_none()));
            assert_eq!(containers().await[0].state, "running");
            let jobs = serde_json::to_value(ctx.operations.jobs(&name).unwrap()).unwrap();
            assert_eq!(jobs[0]["schedule"], "0 3 * * *");

            // Roll back from a good second release to the first; deploys are then held.
            configure("alpine:3", "two", "0 3 * * *");
            assert_eq!(settle(&ctx).await, Pass::Done(true), "{:?}", ctx.app(&name, |s| s.error.clone()));
            let second = current().unwrap();
            assert_ne!(second, first);
            history::rollback(&ctx, &name, &first_entry.id).await.unwrap();
            assert_eq!(current().unwrap(), first);
            assert_eq!(settle(&ctx).await, Pass::Done(false));
            assert_eq!(current().unwrap(), first, "held after rollback");

            // A container that was removed by hand comes back as it was, on hold or not.
            docker::output(docker(["rm", "-f", &containers().await[0].id])).await.unwrap();
            assert!(!containers().await.iter().any(|c| c.state == "running"));
            settle(&ctx).await;
            assert_eq!(containers().await[0].state, "running", "{:?}", ctx.app(&name, |s| s.error.clone()));
            assert_eq!(current().unwrap(), first);
            assert!(ctx.app(&name, |s| s.error.is_none() && s.rollback_hold));

            // One that was stopped stays stopped until someone asks for a sync.
            docker::output(docker(["stop", "-t", "0", &containers().await[0].id])).await.unwrap();
            settle(&ctx).await;
            assert_ne!(containers().await[0].state, "running");
            ctx.infra.lock().unwrap().requested = 1;
            settle(&ctx).await;
            assert_eq!(containers().await[0].state, "running");
            ctx.infra.lock().unwrap().completed = 1;

            // Removing the app stops it and keeps its volume.
            std::fs::remove_dir_all(&app).unwrap();
            assert_eq!(settle(&ctx).await, Pass::Done(true), "{:?}", ctx.problems.lock().unwrap());
            assert!(containers().await.is_empty());
            assert!(history::list(&ctx, &name).is_empty());
            assert_eq!(docker::volumes(&name).await.unwrap(), [format!("{name}_data")]);
        });
        let result = futures::FutureExt::catch_unwind(result).await;

        let filter = format!("label=com.docker.compose.project={name}");
        if let Ok(ids) = docker::output(docker(["ps", "-aq", "--filter", &filter])).await {
            for id in ids.split_whitespace() {
                let _ = docker::output(docker(["rm", "-f", id])).await;
            }
        }
        for image in &images {
            let key = history::image_key(image).unwrap();
            let _ = docker::output(docker(["rm", "-f", &format!("automata-retained-{key}")])).await;
            let _ = docker::output(docker(["image", "rm", &format!("automata-retained:{key}")])).await;
        }
        let _ = docker::output(docker(["volume", "rm", &format!("{name}_data")])).await;
        let _ = docker::output(docker(["network", "rm", &format!("{name}_default")])).await;
        leave_network().await;
        let _ = std::fs::remove_dir_all(root);
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}
