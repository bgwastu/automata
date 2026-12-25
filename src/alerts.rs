//! Everything that needs attention, listed by the dashboard and sent to the alert webhook.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::json;

use crate::access;
use crate::config::Auth;
use crate::ctx::{Ctx, now_ms};
use crate::docker::{self, Container};

const CHECK_EVERY: Duration = Duration::from_secs(60);
const DISK_FULL_PERCENT: u64 = 90;
const DETAIL_LIMIT: usize = 300;
/// Backups run one at a time, so the last of them starts well after the schedule says.
const BACKUP_GRACE_MS: i64 = 3 * 3_600_000;

#[derive(Clone, Debug, Serialize)]
pub struct Issue {
    /// Identifies the problem, so it is sent once and resolved once.
    pub key: String,
    pub app: Option<String>,
    pub title: String,
    pub detail: String,
    /// Whether it goes to the webhook, or only to the dashboard.
    #[serde(skip)]
    pub alert: bool,
}

fn issue(key: impl Into<String>, app: Option<&str>, title: impl Into<String>, detail: impl Into<String>) -> Issue {
    Issue { key: key.into(), app: app.map(str::to_string), title: title.into(), detail: detail.into(), alert: true }
}

fn local_time(at: i64) -> String {
    chrono::DateTime::from_timestamp_millis(at)
        .map(|at| at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

pub fn unhealthy(container: &Container) -> bool {
    container.health.as_deref() == Some("unhealthy")
        || container.state == "restarting"
        || (container.state == "exited" && !container.status.starts_with("Exited (0)"))
}

/// The line that says what went wrong. Docker ends its output with the error, after progress
/// lines; a release that did not stay up starts with the reason, followed by container output,
/// which does not belong in a chat.
pub fn summary(detail: &str) -> &str {
    let mut lines = detail.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.next().unwrap_or_default();
    if first.ends_with("keeps failing after start") { first } else { lines.next_back().unwrap_or(first) }
}

/// Used and total bytes of the filesystem holding `path`.
pub fn disk_usage(path: &Path) -> Option<(u64, u64)> {
    let output = std::process::Command::new("df").arg("-Pk").arg(path).env("LC_ALL", "C").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let line = std::str::from_utf8(&output.stdout).ok()?.lines().nth(1)?;
    let mut fields = line.split_whitespace().skip(1);
    let capacity: u64 = fields.next()?.parse().ok()?;
    let used: u64 = fields.next()?.parse().ok()?;
    Some((used * 1024, capacity * 1024))
}

/// The problems right now. `containers` is the Docker error when it could not be asked.
pub fn issues(ctx: &Ctx, containers: Result<&[Container], &str>, disk: Option<(u64, u64)>) -> Vec<Issue> {
    let mut found = Vec::new();
    let config = ctx.config();
    if let Err(error) = containers {
        found.push(issue("docker", None, "Docker is unavailable", error));
    }
    let infra = ctx.infra.lock().unwrap().clone();
    if let Some(error) = &infra.error {
        found.push(issue("infra", None, "Infra sync is incomplete", error));
    }
    if let Some(error) = ctx.tunnel_error.lock().unwrap().as_ref() {
        found.push(issue("tunnel", None, "Tunnel sync failed", error));
    }
    let update = ctx.self_status.lock().unwrap().clone();
    if let Some(error) = &update.error {
        let title = if update.install_failed { "Automata update failed" } else { "Could not check for updates" };
        let mut failed = issue("self-update", None, title, error);
        // A check that could not reach GitHub is tried again later and is not worth a message.
        failed.alert = update.install_failed;
        found.push(failed);
    }
    if let Some(problem) = &ctx.access.management.lock().unwrap().problem {
        found.push(issue("access", None, "Access rules could not be verified", problem));
    }
    if let Some((used, capacity)) = disk
        && capacity > 0
        && used * 100 / capacity >= DISK_FULL_PERCENT
    {
        let percent = used * 100 / capacity;
        found.push(issue("disk", None, "Disk is nearly full", format!("{percent}% of the disk is used")));
    }
    let Some(config) = config else { return found };
    if config.dashboard.auth == Auth::Open {
        let mut open =
            issue("auth", None, "Dashboard sign-in is off", "Anyone who can reach the dashboard can view it.");
        open.alert = false;
        found.push(open);
    }
    if config.dashboard.auth == Auth::Access
        && let access::Mode::Failed(error) = ctx.access.mode()
    {
        found.push(issue("access-check", None, "Cloudflare Access check failed", error));
    }
    for (name, error) in &config.invalid {
        found.push(issue(format!("app:{name}:config"), Some(name), format!("{name} has invalid config"), error));
    }
    let problems = ctx.problems.lock().unwrap().clone();
    for (name, problem) in problems.iter().filter(|(name, _)| !config.apps.iter().any(|a| &a.name == *name)) {
        found.push(issue(format!("app:{name}:error"), Some(name), format!("{name} needs attention"), problem));
    }
    for app in &config.apps {
        let name = app.name.as_str();
        let busy = ctx.busy_task(name).is_some();
        let Some(state) = ctx.state(|s| s.apps.get(name).cloned()) else {
            if let Some(problem) = problems.get(name) {
                found.push(issue(format!("app:{name}:error"), Some(name), format!("{name} needs attention"), problem));
            }
            continue;
        };
        if let Some(error) = problems.get(name).or(state.error.as_ref()) {
            let title = match state.failed {
                Some(_) => format!("{name}: deploy failed"),
                None => format!("{name} needs attention"),
            };
            found.push(issue(format!("app:{name}:error"), Some(name), title, error));
        }
        if let Some(backup) = &state.backup {
            let message = backup.message.clone().unwrap_or_default();
            if !backup.ok {
                found.push(issue(format!("app:{name}:backup"), Some(name), format!("{name}: backup failed"), message));
            } else if !message.is_empty() {
                let title = format!("{name}: backup is incomplete");
                found.push(issue(format!("app:{name}:coverage"), Some(name), title, message));
            }
        }
        if let Some(plan) = &app.backup {
            // Counted from the last attempt, or from the deploy when there has been none.
            let last = state.backup.as_ref().map(|b| b.at);
            let since = last.or(state.current.as_ref().map(|c| c.at));
            let due = since.and_then(|at| crate::sched::next_after(&plan.schedule, at));
            if let Some(due) = due.filter(|due| !busy && now_ms() - due > BACKUP_GRACE_MS) {
                let last = last.map_or("None yet".into(), |at| format!("Last: {}", local_time(at)));
                let detail = format!("{last}. Due: {}", local_time(due));
                found.push(issue(
                    format!("app:{name}:overdue"),
                    Some(name),
                    format!("{name}: backup is overdue"),
                    detail,
                ));
            }
            if let Ok(Some(test)) = ctx.operations.last_activity(name, "restore_test")
                && !test.ok
            {
                let title = format!("{name}: test restore failed");
                found.push(issue(format!("app:{name}:restore"), Some(name), title, test.message.unwrap_or_default()));
            }
        }
        if !app.jobs.is_empty() {
            for (job, detail) in ctx.operations.failing_jobs(name).unwrap_or_default() {
                let title = format!("{name}: job {job} failed");
                found.push(issue(format!("app:{name}:job:{job}"), Some(name), title, detail));
            }
        }
        if let Some(images) = state.images.as_ref().filter(|outcome| !outcome.ok) {
            let title = format!("{name}: image update failed");
            let detail = images.message.clone().unwrap_or_default();
            found.push(issue(format!("app:{name}:image"), Some(name), title, detail));
        }
        // Containers stop and start while a task runs.
        if let Ok(containers) = containers
            && !busy
            && state.current.is_some()
        {
            let own: Vec<_> = containers.iter().filter(|c| c.app == name).collect();
            let bad: Vec<_> = own.iter().filter(|c| unhealthy(c)).map(|c| c.service.as_str()).collect();
            let detail = if !bad.is_empty() {
                Some(format!("{} is failing", bad.join(", ")))
            } else if !own.iter().any(|c| c.state == "running") {
                Some("no container is running".into())
            } else {
                None
            };
            if let Some(detail) = detail {
                found.push(issue(format!("app:{name}:health"), Some(name), format!("{name} is unhealthy"), detail));
            }
        }
    }
    found
}

/// Send each new problem once, and once more when it goes away. A problem must last two checks
/// either way, so a blip sends nothing.
pub async fn run(ctx: Arc<Ctx>) {
    let mut previous: Option<BTreeSet<String>> = None;
    loop {
        tokio::time::sleep(CHECK_EVERY).await;
        let Some(url) = ctx.config().and_then(|c| c.secrets.notify_url.clone()) else {
            previous = None;
            continue;
        };
        if ctx.infra.lock().unwrap().synced_at.is_none() {
            continue;
        }
        let containers = docker::containers().await.map_err(|e| format!("{e:#}"));
        let data = ctx.data().to_path_buf();
        let disk = tokio::task::spawn_blocking(move || disk_usage(&data)).await.ok().flatten();
        let now = issues(&ctx, containers.as_deref().map_err(String::as_str), disk);
        let keys: BTreeSet<String> = now.iter().filter(|i| i.alert).map(|i| i.key.clone()).collect();
        if let Some(previous) = &previous
            && let Err(error) = deliver(&ctx, &url, &now, previous, containers.is_ok()).await
        {
            tracing::warn!("sending alerts: {error:#}");
        }
        previous = Some(keys);
    }
}

async fn deliver(ctx: &Ctx, url: &str, now: &[Issue], previous: &BTreeSet<String>, docker_ok: bool) -> Result<()> {
    let sent = ctx.operations.alerts()?;
    for item in now.iter().filter(|i| i.alert && previous.contains(&i.key)) {
        if !sent.iter().any(|(key, _)| *key == item.key) {
            send(ctx, url, "firing", &item.title, &item.detail, item.app.as_deref()).await?;
            ctx.operations.add_alert(&item.key, &item.title)?;
        }
    }
    for (key, title) in &sent {
        let app = key.strip_prefix("app:").and_then(|rest| rest.split(':').next());
        // Health cannot be judged without Docker, or in the middle of a task.
        let unknown = key.ends_with(":health") && (!docker_ok || app.is_some_and(|a| ctx.busy_task(a).is_some()));
        if !unknown && !previous.contains(key) && !now.iter().any(|i| &i.key == key) {
            send(ctx, url, "resolved", title, "", app).await?;
            ctx.operations.remove_alert(key)?;
        }
    }
    Ok(())
}

/// Post one alert. `text` is what Slack shows and `content` what Discord shows.
pub async fn send(ctx: &Ctx, url: &str, status: &str, title: &str, detail: &str, app: Option<&str>) -> Result<()> {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let host = match host.trim() {
        "" => "automata",
        host => host,
    };
    let detail: String = summary(detail).chars().take(DETAIL_LIMIT).collect();
    let mut text = match status {
        "resolved" => format!("[{host}] Resolved: {title}"),
        _ => format!("[{host}] {title}"),
    };
    if !detail.is_empty() {
        text = format!("{text}\n{detail}");
    }
    let body = json!({ "text": text, "content": text, "status": status, "title": title, "app": app, "host": host });
    ctx.http
        .post(url.trim())
        .timeout(Duration::from_secs(15))
        .json(&body)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.without_url())
        .context("alert webhook")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, Env};
    use crate::ctx::Outcome;

    #[test]
    fn the_summary_is_the_error_and_never_container_output() {
        assert_eq!(
            summary(" Image a Pulling \n Image a Error\nError response from daemon: denied\n"),
            "Error response from daemon: denied"
        );
        assert_eq!(summary("web keeps failing after start\npassword=hunter2"), "web keeps failing after start");
        assert_eq!(summary("one line"), "one line");
        assert_eq!(summary(""), "");
    }

    #[tokio::test]
    async fn alerts_are_sent_once_after_two_checks_and_resolved_once() {
        let dir = std::env::temp_dir().join(format!("automata-alerts-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("apps/web")).unwrap();
        std::fs::write(dir.join("automata.yml"), "tunnel: automata\n").unwrap();
        std::fs::write(dir.join("apps/web/automata.yml"), "image: alpine\n").unwrap();
        let ctx = Ctx::new(Env {
            data: dir.join("data"),
            infra: dir.display().to_string(),
            github_token: None,
            port: 0,
            release_repo: String::new(),
        })
        .unwrap();
        *ctx.config.write().unwrap() = Some(Arc::new(config::load(&dir).unwrap()));

        let received = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let store = received.clone();
        let app = axum::Router::new().fallback(move |axum::Json(body): axum::Json<serde_json::Value>| {
            store.lock().unwrap().push(body);
            async { "ok" }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        ctx.app("web", |a| {
            a.failed = Some("rev".into());
            a.error = Some("Image web Pulling\nsecret output".into());
        });
        let now = issues(&ctx, Ok(&[]), None);
        deliver(&ctx, &url, &now, &BTreeSet::new(), true).await.unwrap();
        assert!(received.lock().unwrap().is_empty(), "one sighting is not enough");
        let previous = now.iter().map(|i| i.key.clone()).collect();
        deliver(&ctx, &url, &now, &previous, true).await.unwrap();
        deliver(&ctx, &url, &now, &previous, true).await.unwrap();
        {
            let received = received.lock().unwrap();
            assert_eq!(received.len(), 1);
            assert!(received[0]["text"].as_str().unwrap().ends_with("web: deploy failed\nsecret output"));
        }

        ctx.app("web", |a| {
            a.failed = None;
            a.error = None;
        });
        let now = issues(&ctx, Ok(&[]), None);
        deliver(&ctx, &url, &now, &previous, true).await.unwrap();
        deliver(&ctx, &url, &now, &BTreeSet::new(), true).await.unwrap();
        deliver(&ctx, &url, &now, &BTreeSet::new(), true).await.unwrap();
        assert_eq!(received.lock().unwrap().len(), 2);
        assert_eq!(received.lock().unwrap()[1]["status"], "resolved");
        server.abort();
        drop(ctx);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn failed_jobs_and_missed_backups_are_problems() {
        let dir = std::env::temp_dir().join(format!("automata-issues-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("apps/web")).unwrap();
        std::fs::write(dir.join("automata.yml"), "backup: bkp\n").unwrap();
        let app = "image: alpine\nbackup: true\njobs: {tidy: {schedule: '0 0 1 1 *', command: ls}}\n";
        std::fs::write(dir.join("apps/web/automata.yml"), app).unwrap();
        let ctx = Ctx::new(Env {
            data: dir.join("data"),
            infra: dir.display().to_string(),
            github_token: None,
            port: 0,
            release_repo: String::new(),
        })
        .unwrap();
        let config = config::load(&dir).unwrap();
        ctx.operations.reconcile_jobs("web", &config.apps[0].jobs).unwrap();
        *ctx.config.write().unwrap() = Some(Arc::new(config));
        let keys = || issues(&ctx, Err("off"), None).into_iter().map(|i| i.key).collect::<Vec<_>>();
        let hour = 3_600_000;
        ctx.app("web", |a| a.backup = Some(Outcome { at: now_ms() - hour, ok: true, message: None }));
        assert_eq!(keys(), ["docker"]);

        ctx.app("web", |a| a.backup = Some(Outcome { at: now_ms() - 48 * hour, ok: true, message: None }));
        let failed = Outcome { at: 1, ok: false, message: Some("damaged".into()) };
        ctx.operations.record_activity("web", "restore_test", &failed).unwrap();
        let run = |status: &str| {
            let id = serde_json::to_value(ctx.operations.jobs("web").unwrap()).unwrap()[0]["id"].as_i64().unwrap();
            ctx.operations.enqueue("web", id).unwrap();
            let run = ctx.operations.pending(false).unwrap().remove(0);
            ctx.operations.claim(run.id).unwrap();
            ctx.operations.finish("web", run.id, status, None, "").unwrap();
        };
        run("timed_out");
        assert_eq!(keys(), ["docker", "app:web:overdue", "app:web:restore", "app:web:job:tidy"]);

        // A cancelled run says nothing about the job; a good one clears it.
        run("cancelled");
        assert!(keys().contains(&"app:web:job:tidy".into()));
        run("succeeded");
        assert!(!keys().contains(&"app:web:job:tidy".into()));
        drop(ctx);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
