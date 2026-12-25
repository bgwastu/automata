//! Scheduled one-off Compose commands using the active release's retained image.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::json;
use tokio::time::{Instant, sleep, timeout};

use crate::ctx::{Ctx, write_private};
use crate::deploy;
use crate::docker::{self, docker};
use crate::history;
use crate::operations::{JobSpec, Pending};

pub const MAX_CONCURRENT: usize = 2;
pub const RUN_LABEL: &str = "automata.job-run";
const DOCKER_TIMEOUT: Duration = Duration::from_secs(45);
const POLL: Duration = Duration::from_secs(1);
const LOG_LIMIT: usize = 48 * 1024;

pub async fn run(ctx: Arc<Ctx>) {
    loop {
        sleep(POLL).await;
        let Some(config) = ctx.config() else { continue };
        let available = |name: &str| config.apps.iter().any(|app| app.name == name);
        let result = (|| -> Result<()> {
            if ctx.operations.schedule(available)? {
                ctx.changed();
            }
            for run in ctx.operations.pending(false)? {
                if available(&run.app) {
                    ctx.dispatch_job(run);
                } else if ctx.operations.claim(run.id)?.is_some() {
                    ctx.operations.finish(&run.app, run.id, "failed", Some("App is no longer configured"), "")?;
                    ctx.changed();
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            tracing::error!("job scheduler: {error:#}");
        }
    }
}

pub async fn recover(ctx: &Ctx) -> Result<()> {
    for run in ctx.operations.pending(true)? {
        let logs = cleanup(&run, true).await?;
        ctx.operations.finish(&run.app, run.id, "interrupted", Some("Automata stopped during this run"), &logs)?;
    }
    Ok(())
}

pub async fn execute(ctx: &Ctx, run: Pending) {
    if let Err(error) = execute_claimed(ctx, &run).await {
        tracing::error!("job run {}: {error:#}", run.id);
    }
}

async fn execute_claimed(ctx: &Ctx, run: &Pending) -> Result<()> {
    let Some(spec) = ctx.operations.claim(run.id)? else { return Ok(()) };
    ctx.changed();
    let result = start_and_wait(ctx, run, &spec).await;
    let (mut status, message) = match &result {
        Ok((status, message)) => (*status, message.clone()),
        Err(error) => ("failed", Some(format!("{error:#}"))),
    };
    let stop = !matches!(result, Ok(("succeeded", _)) | Ok(("failed", _)));
    let logs = loop {
        match cleanup(run, stop).await {
            Ok(logs) => break logs,
            Err(error) => {
                tracing::warn!("could not clean up job run {}: {error:#}; retrying", run.id);
                sleep(Duration::from_secs(5)).await;
            }
        }
    };
    if status != "succeeded" && ctx.operations.cancelling(run.id)? {
        status = "cancelled";
    }
    ctx.operations.finish(&run.app, run.id, status, message.as_deref(), &logs)?;
    ctx.changed();
    Ok(())
}

async fn start_and_wait(ctx: &Ctx, run: &Pending, spec: &JobSpec) -> Result<(&'static str, Option<String>)> {
    if ctx.operations.cancelling(run.id)? {
        return Ok(("cancelled", None));
    }
    let release = history::active(ctx, &run.app).context("app has no recorded deployment")?;
    let compose = release.release.as_ref().context("the active deployment has no retained Compose file")?;
    let service = match spec.service.as_str() {
        "" => only_service(&release.images).context("the app has several services, so the job must name one")?,
        service => service,
    };
    let image = release.images.get(service).context("the service is not in the active deployment")?;
    let tag = format!("automata-retained:{}", history::image_key(image)?);
    let local: String =
        timeout(DOCKER_TIMEOUT, docker::output(docker(["image", "inspect", "-f", "{{.Id}}", &tag]))).await??;
    if local.trim() != image {
        bail!("the retained service image does not match the active deployment");
    }
    let file = compose.dir.join(format!("{}.json", run.container));
    let override_json = json!({ "services": { (service): {
        "image": tag, "restart": "no", "healthcheck": { "disable": true }
    } } });
    write_private(&file, &serde_json::to_vec(&override_json)?).await?;
    let label = format!("{RUN_LABEL}={}", run.container);
    let mut args = vec![
        "run",
        "-d",
        "-T",
        "--no-deps",
        "--pull",
        "never",
        "--name",
        &run.container,
        "--label",
        &label,
        "--entrypoint",
        &spec.command[0],
        service,
    ];
    args.extend(spec.command.iter().skip(1).map(String::as_str));
    let start = timeout(DOCKER_TIMEOUT, async {
        docker::output(deploy::compose_with(&run.app, compose, Some(&file), &args)?).await
    })
    .await;
    let _ = tokio::fs::remove_file(&file).await;
    start.context("creating job container timed out")??;
    let id = owned(run).await?.context("job container could not be found")?;
    let actual = timeout(DOCKER_TIMEOUT, docker::output(docker(["inspect", "-f", "{{.Image}}", &id]))).await??;
    if actual.trim() != image {
        bail!("job container did not use the retained image");
    }

    let wait = docker::output(docker(["wait", &id]));
    tokio::pin!(wait);
    let deadline = Instant::now() + Duration::from_secs(spec.timeout_seconds.into());
    loop {
        tokio::select! {
            result = &mut wait => {
                let exit: i32 = result?.trim().parse().context("reading the job exit status")?;
                return Ok(if exit == 0 { ("succeeded", None) } else { ("failed", Some(format!("Exit status {exit}"))) });
            }
            _ = sleep(POLL) => {
                if ctx.operations.cancelling(run.id)? {
                    return Ok(("cancelled", None));
                }
                if Instant::now() >= deadline {
                    return Ok(("timed_out", Some(format!("Exceeded {} seconds", spec.timeout_seconds))));
                }
            }
        }
    }
}

/// The service a job runs in when it names none.
pub fn only_service(images: &std::collections::BTreeMap<String, String>) -> Option<&str> {
    let mut services = images.keys();
    services.next().filter(|_| services.next().is_none()).map(String::as_str)
}

async fn owned(run: &Pending) -> Result<Option<String>> {
    let label = format!("label={RUN_LABEL}={}", run.container);
    let out =
        timeout(DOCKER_TIMEOUT, docker::output(docker(["ps", "-aq", "--no-trunc", "--filter", &label]))).await??;
    let mut lines = out.lines().filter(|s| !s.is_empty());
    let id = lines.next().map(str::to_string);
    if lines.next().is_some() {
        bail!("more than one container has this job run label");
    }
    Ok(id)
}

async fn cleanup(run: &Pending, stop: bool) -> Result<String> {
    let Some(id) = owned(run).await? else { return Ok(String::new()) };
    if stop {
        timeout(DOCKER_TIMEOUT, docker::output(docker(["stop", "--time", "5", &id]))).await??;
    }
    let mut logs = String::new();
    let capture = timeout(
        DOCKER_TIMEOUT,
        docker::run(docker(["logs", "--tail", "500", &id]), |line| {
            logs.push_str(line);
            logs.push('\n');
            let mut trim = logs.len().saturating_sub(LOG_LIMIT);
            while !logs.is_char_boundary(trim) {
                trim += 1;
            }
            logs.drain(..trim);
        }),
    )
    .await;
    if !matches!(capture, Ok(Ok(ref out)) if out.ok) {
        logs.push_str("Docker could not read this run’s logs.\n");
    }
    timeout(DOCKER_TIMEOUT, docker::output(docker(["rm", "-v", &id]))).await??;
    Ok(logs)
}
