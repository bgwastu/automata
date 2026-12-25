//! Thin wrappers over the docker CLI, which Compose needs anyway.

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

pub fn docker<I, S>(args: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut cmd = Command::new("docker");
    // Compose files can interpolate the environment, so keep Automata's own secrets out of it.
    cmd.args(args).stdin(Stdio::null()).kill_on_drop(true);
    for key in ["GITHUB_TOKEN", "CLOUDFLARE_API_TOKEN", "DASHBOARD_PASSWORD", crate::secrets::PASSPHRASE_ENV] {
        cmd.env_remove(key);
    }
    cmd
}

pub struct Output {
    pub ok: bool,
    /// The last 20 lines of output, for error messages.
    pub tail: String,
}

/// Run a command, passing each line of stdout and stderr to `on_line`.
pub async fn run(mut cmd: Command, mut on_line: impl FnMut(&str)) -> Result<Output> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting docker")?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    forward(child.stdout.take().unwrap(), tx.clone());
    forward(child.stderr.take().unwrap(), tx);
    let mut tail = VecDeque::new();
    while let Some(line) = rx.recv().await {
        on_line(&line);
        if tail.len() == 20 {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    let status = child.wait().await?;
    Ok(Output { ok: status.success(), tail: Vec::from(tail).join("\n") })
}

/// A hung pull, build or daemon must not hold the app, and the queue behind it, forever.
const MUST_LIMIT: Duration = Duration::from_secs(3600);
/// Longer than the longest job timeout, which waits on `output`.
const OUTPUT_LIMIT: Duration = Duration::from_secs(2 * 3600);

/// Run a command and fail with its output if it exits non-zero.
pub async fn must(cmd: Command, on_line: impl FnMut(&str)) -> Result<()> {
    let out = tokio::time::timeout(MUST_LIMIT, run(cmd, on_line)).await.context("docker took over an hour")??;
    if !out.ok {
        bail!("{}", if out.tail.is_empty() { "command failed".into() } else { out.tail });
    }
    Ok(())
}

/// Run a command and return its stdout.
pub async fn output(mut cmd: Command) -> Result<String> {
    let out = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output();
    let out = tokio::time::timeout(OUTPUT_LIMIT, out).await.context("docker timed out")?.context("starting docker")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn forward(stream: impl AsyncRead + Unpin + Send + 'static, tx: mpsc::UnboundedSender<String>) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
}

#[derive(Debug, Clone)]
pub struct Container {
    pub id: String,
    pub app: String,
    pub service: String,
    pub name: String,
    pub state: String,
    pub health: Option<String>,
    pub status: String,
    pub image: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PsLine {
    #[serde(rename = "ID")]
    id: String,
    names: String,
    image: String,
    state: String,
    status: String,
    labels: String,
}

/// Every container Automata started, running or not.
pub async fn containers() -> Result<Vec<Container>> {
    let out = output(docker(["ps", "-a", "--filter", "label=automata.app", "--format", "{{json .}}"])).await?;
    let lines: Vec<PsLine> =
        out.lines().filter(|l| !l.is_empty()).map(serde_json::from_str).collect::<Result<_, _>>()?;
    Ok(lines
        .into_iter()
        .filter_map(|c| {
            let labels: HashMap<&str, &str> = c.labels.split(',').filter_map(|kv| kv.split_once('=')).collect();
            if labels.contains_key(crate::jobs::RUN_LABEL) {
                return None;
            }
            let health = ["unhealthy", "healthy", "health: starting"]
                .into_iter()
                .find(|h| c.status.contains(&format!("({h})")))
                .map(|h| h.trim_start_matches("health: ").to_string());
            Some(Container {
                app: labels.get("automata.app").unwrap_or(&"").to_string(),
                service: labels.get("com.docker.compose.service").map_or(c.names.clone(), |s| s.to_string()),
                name: c.names,
                id: c.id,
                state: c.state,
                health,
                status: c.status,
                image: c.image,
            })
        })
        .collect())
}

/// Resolve a dashboard container ID to an immutable full ID, after checking its app label.
pub async fn app_container_id(app: &str, id: &str) -> Option<String> {
    if !matches!(id.len(), 12 | 64) || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let record = output(docker([
        "inspect",
        "--type=container",
        "--format",
        "{{.Id}} {{index .Config.Labels \"automata.app\"}}",
        id,
    ]))
    .await
    .ok()?;
    let (full_id, owner) = record.trim_end().split_once(' ')?;
    (owner == app
        && full_id.len() == 64
        && full_id.starts_with(&id.to_ascii_lowercase())
        && full_id.bytes().all(|c| c.is_ascii_hexdigit()))
    .then(|| full_id.into())
}

/// Create the shared network if needed and return its gateway address on the host.
pub async fn ensure_network(name: &str) -> Result<String> {
    let inspect = || docker(["network", "inspect", name, "-f", "{{range .IPAM.Config}}{{.Gateway}} {{end}}"]);
    if output(inspect()).await.is_err() {
        output(docker(["network", "create", "-o", &format!("com.docker.network.bridge.name={name}0"), name])).await?;
    }
    let out = output(inspect()).await?;
    out.split_whitespace().find(|ip| ip.contains('.')).map(str::to_string).context("network has no IPv4 gateway")
}

/// Compose projects that have a named volume.
pub async fn projects_with_volumes() -> Result<std::collections::BTreeSet<String>> {
    let label = "com.docker.compose.project";
    let format = format!("{{{{.Label \"{label}\"}}}}");
    let filter = format!("label={label}");
    let out = output(docker(["volume", "ls", "--filter", &filter, "--format", &format])).await?;
    Ok(out.lines().filter(|l| !l.is_empty()).map(str::to_string).collect())
}

/// Named volumes Compose created for a project.
pub async fn volumes(project: &str) -> Result<Vec<String>> {
    let filter = format!("label=com.docker.compose.project={project}");
    let out = output(docker(["volume", "ls", "-q", "--filter", &filter])).await?;
    Ok(out.lines().filter(|l| !l.is_empty()).map(str::to_string).collect())
}

/// Dangling images and build cache older than this are deleted by the cleanup job.
const UNUSED_FOR: &str = "until=72h";

/// Keep the disk from filling with old images and build cache. Images any container uses, running
/// or stopped, and tagged images Automata never deployed are kept. Also pulls a new cloudflared,
/// which the next sync starts.
pub async fn cleanup(ctx: &crate::ctx::Ctx) {
    let log = |l: &str| {
        tracing::info!("cleanup: {l}");
        ctx.log("automata", l);
    };
    ctx.log_clear("automata");
    if !ctx.save_state().await {
        log("skipping cleanup because the current rollback history could not be saved");
        return;
    }
    if let Err(error) = crate::history::prune_guards(ctx).await {
        log(&format!("removing expired rollback image guards failed: {error:#}"));
    }
    // Only dangling images: tagged images that Automata did not create may belong to something
    // else on this host. Releases that expired were removed with their guards above.
    let steps: [(&str, Vec<&str>); 3] = [
        ("pulling cloudflared", vec!["pull", "--quiet", crate::tunnel::IMAGE]),
        ("removing dangling images", vec!["image", "prune", "-f", "--filter", UNUSED_FOR]),
        ("removing old build cache", vec!["builder", "prune", "-af", "--filter", UNUSED_FOR]),
    ];
    for (what, args) in steps {
        log(what);
        match output(docker(args)).await {
            Ok(out) => {
                if let Some(l) = out.lines().rev().find(|l| l.contains("reclaimed")) {
                    log(l.trim());
                }
            }
            Err(e) => log(&format!("{what} failed: {e:#}")),
        }
    }
    ctx.reconcile();
}

pub async fn unpause_all() {
    let Ok(ids) = output(docker(["ps", "-q", "--filter", "label=automata.app", "--filter", "status=paused"])).await
    else {
        return;
    };
    let ids: Vec<&str> = ids.split_whitespace().collect();
    if !ids.is_empty() {
        tracing::warn!("unpausing {} container(s) left paused", ids.len());
        let _ = output(docker(["unpause"].into_iter().chain(ids))).await;
    }
}
