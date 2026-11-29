//! Volume backups: each run uploads a gzipped tar of the app's volumes to R2 as one object,
//! `<prefix><tier>/<app>/<time>.tar.gz`. R2 expires each tier by age, so a backup is a plain file you can download.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{Datelike, Local, Utc};
use rusty_s3::S3Action;
use rusty_s3::actions::ListObjectsV2;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::config::{App, BackupMode, BackupRepo, Keep};
use crate::ctx::{Ctx, Outcome, now_ms};
use crate::deploy::compose;
use crate::docker::{self, docker};
use crate::tunnel::R2;

const IMAGE: &str = "alpine:3";
/// R2 wants every part but the last to be the same size.
const PART: usize = 16 << 20;
const SIGNED: Duration = Duration::from_secs(3600);
const TIERS: [&str; 3] = ["daily", "weekly", "monthly"];
const TIME: &str = "%Y%m%dT%H%M%SZ";

/// A throwaway container with the volumes mounted, running `script` at the lowest CPU priority.
fn helper(mounts: &[String], script: &str) -> Command {
    let mut a: Vec<String> = ["run", "--rm", "-i", "--cpu-shares", "128"].map(String::from).to_vec();
    for m in mounts {
        a.extend(["-v".into(), m.clone()]);
    }
    a.extend([IMAGE, "nice", "-n", "19", "sh", "-c", script].map(String::from));
    docker(a)
}

/// The first run on the 1st of a month is monthly, the first on a Sunday weekly, the rest daily.
/// Days are the host's, like the backup schedule.
fn tier(keep: &Keep, now: chrono::DateTime<Local>, earlier_today: bool) -> &'static str {
    if !earlier_today && keep.monthly > 0 && now.day() == 1 {
        "monthly"
    } else if !earlier_today && keep.weekly > 0 && now.weekday() == chrono::Weekday::Sun {
        "weekly"
    } else {
        "daily"
    }
}

fn staging(ctx: &Ctx, file: &str) -> Result<PathBuf> {
    let dir = ctx.data().join("tmp");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(file))
}

/// The longest the app may stay paused while its volumes are copied.
const PAUSE_LIMIT: Duration = Duration::from_secs(15 * 60);

/// Tar and gzip the volumes into `file`. With `pause`, the app's running containers are frozen
/// for the copy, so databases like SQLite are captured at one instant, as after a power cut.
async fn archive(ctx: &Ctx, name: &str, vols: &[String], file: &Path, pause: bool) -> Result<u64> {
    let paused: Vec<String> = if pause {
        let ids: Vec<String> = docker::containers()
            .await?
            .into_iter()
            .filter(|c| c.app == name && c.state == "running")
            .map(|c| c.id)
            .collect();
        if !ids.is_empty() {
            ctx.log(name, format!("pausing {} container{}", ids.len(), if ids.len() == 1 { "" } else { "s" }));
            docker::must(docker(["pause"].into_iter().map(String::from).chain(ids.clone())), |l| ctx.log(name, l))
                .await
                .context("pausing")?;
        }
        ids
    } else {
        vec![]
    };
    let copied = async {
        let out = tokio::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(file).await?;
        let mounts: Vec<String> = vols.iter().map(|v| format!("{v}:/volumes/{v}:ro")).collect();
        let mut child = helper(&mounts, "cd /volumes && tar -c . | gzip -6")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        docker::forward(child.stderr.take().unwrap(), tx);
        let mut stdout = child.stdout.take().unwrap();
        let mut out = tokio::io::BufWriter::new(out);
        let size = tokio::time::timeout(PAUSE_LIMIT, tokio::io::copy(&mut stdout, &mut out)).await;
        out.flush().await?;
        if size.is_err() {
            let _ = child.kill().await;
        }
        let status = child.wait().await?;
        while let Ok(l) = rx.try_recv() {
            ctx.log(name, l);
        }
        let size = size.map_err(|_| anyhow::anyhow!("copying the volumes took over 15 minutes"))??;
        if !status.success() {
            bail!("tar exited with {status}");
        }
        anyhow::Ok(size)
    }
    .await;
    if !paused.is_empty() {
        let res = docker::must(docker(["unpause"].into_iter().map(String::from).chain(paused)), |l| ctx.log(name, l));
        match res.await {
            Ok(()) => ctx.log(name, "resumed"),
            Err(e) => ctx.log(name, format!("resuming failed: {e:#}")),
        }
    }
    copied
}

pub async fn backup(ctx: &Ctx, repo: &BackupRepo, app: &App) {
    let name = &app.name;
    ctx.log_clear(name);
    let file = staging(ctx, &format!("{name}.tar.gz"));
    let result = async {
        let file = file.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let vols = docker::volumes(name).await?;
        if vols.is_empty() {
            bail!("app has no volumes to back up");
        }
        let config = ctx.config().context("the infra repo is not loaded")?;
        let r2 = crate::tunnel::r2(ctx, &config, repo).await?;
        let mode = app.backup.as_ref().map_or(BackupMode::Pause, |b| b.mode);
        if let Some(b) = &app.backup
            && let (BackupMode::Hook, Some(before), Some(service)) = (b.mode, &b.before, &b.service)
        {
            ctx.log(name, format!("running before hook in {service}"));
            let filters = [
                format!("label=com.docker.compose.project={name}"),
                format!("label=com.docker.compose.service={service}"),
            ];
            let ids = docker::output(docker(["ps", "-q", "--filter", &filters[0], "--filter", &filters[1]])).await?;
            let id = ids.split_whitespace().next().with_context(|| format!("service {service} is not running"))?;
            docker::must(docker(["exec", id, "sh", "-c", before]), |l| ctx.log(name, l))
                .await
                .context("before hook")?;
        }

        let now = Local::now();
        let today = ctx.app(name, |s| {
            s.backup.as_ref().is_some_and(|b| {
                b.ok && chrono::DateTime::from_timestamp_millis(b.at)
                    .is_some_and(|t| t.with_timezone(&Local).date_naive() == now.date_naive())
            })
        });
        let key = key(repo, tier(&repo.keep, now, today), name, now.with_timezone(&Utc));
        ctx.log(name, format!("copying {}", vols.join(", ")));
        archive(ctx, name, &vols, file, mode == BackupMode::Pause).await?;
        let size = upload_file(ctx, &r2, &key, file).await?;
        ctx.log(name, format!("uploaded {} to {key}", human(size)));
        Ok(())
    }
    .await;
    if let Ok(f) = &file {
        let _ = tokio::fs::remove_file(f).await;
    }
    let outcome = match result {
        Ok(()) => Outcome { at: now_ms(), ok: true, message: None },
        Err(e) => {
            ctx.log(name, format!("failed: {e:#}"));
            Outcome { at: now_ms(), ok: false, message: Some(format!("{e:#}")) }
        }
    };
    record_activity(ctx, name, "backup", &outcome);
    ctx.app(name, |s| s.backup = Some(outcome));
    ctx.save().await;
}

pub fn record_activity(ctx: &Ctx, name: &str, kind: &'static str, outcome: &Outcome) {
    if let Err(error) = ctx.operations.backup(name, kind, outcome) {
        tracing::error!("recording {kind} for {name}: {error:#}");
    }
}

fn key(repo: &BackupRepo, tier: &str, name: &str, at: chrono::DateTime<Utc>) -> String {
    format!("{}{tier}/{name}/{}.tar.gz", repo.prefix, at.format(TIME))
}

async fn upload_file(ctx: &Ctx, r2: &R2, key: &str, file: &Path) -> Result<u64> {
    let f = tokio::fs::File::open(file).await?;
    upload(&ctx.http, r2, key, tokio::io::BufReader::with_capacity(1 << 20, f)).await
}

fn human(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
    }
}

async fn read_part(body: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(PART);
    body.take(PART as u64).read_to_end(&mut buf).await?;
    Ok(buf)
}

/// Stream `body` to `key`: one PUT when it is small, a multipart upload otherwise. Returns the size.
async fn upload(http: &reqwest::Client, r2: &R2, key: &str, mut body: impl AsyncRead + Unpin) -> Result<u64> {
    let first = read_part(&mut body).await?;
    if first.len() < PART {
        let url = r2.bucket.put_object(Some(&r2.creds), key).sign(SIGNED);
        let size = first.len() as u64;
        http.put(url)
            .body(first)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.without_url())
            .context("uploading")?;
        return Ok(size);
    }

    let url = r2.bucket.create_multipart_upload(Some(&r2.creds), key).sign(SIGNED);
    let res = http
        .post(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.without_url())
        .context("starting the upload")?
        .text()
        .await
        .map_err(|e| e.without_url())?;
    let id = rusty_s3::actions::CreateMultipartUpload::parse_response(&res)?.upload_id().to_string();
    let parts = async {
        let mut etags = vec![];
        let mut size = 0u64;
        let mut chunk = first;
        while !chunk.is_empty() {
            size += chunk.len() as u64;
            let n = u16::try_from(etags.len() + 1).context("backup is over 10000 parts")?;
            let url = r2.bucket.upload_part(Some(&r2.creds), key, n, &id).sign(SIGNED);
            let res = http
                .put(url)
                .body(chunk)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| e.without_url())
                .context("uploading")?;
            let etag = res.headers().get("etag").and_then(|e| e.to_str().ok()).context("part has no etag")?;
            etags.push(etag.to_string());
            chunk = read_part(&mut body).await?;
        }
        let done = r2.bucket.complete_multipart_upload(Some(&r2.creds), key, &id, etags.iter().map(String::as_str));
        let url = done.sign(SIGNED);
        http.post(url)
            .body(done.body())
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.without_url())
            .context("finishing the upload")?;
        anyhow::Ok(size)
    };
    let result = parts.await;
    if result.is_err() {
        let url = r2.bucket.abort_multipart_upload(Some(&r2.creds), key, &id).sign(SIGNED);
        let _ = http.delete(url).send().await;
    }
    result
}

#[derive(Serialize)]
pub struct Snapshot {
    /// `<tier>/<time>`
    id: String,
    time: String,
    size: u64,
}

pub async fn snapshots(ctx: &Ctx, repo: &BackupRepo, name: &str) -> Result<Vec<Snapshot>> {
    let config = ctx.config().context("the infra repo is not loaded")?;
    let r2 = crate::tunnel::r2(ctx, &config, repo).await?;
    let mut out = vec![];
    for tier in TIERS {
        let prefix = format!("{}{tier}/{name}/", repo.prefix);
        let mut token: Option<String> = None;
        loop {
            let mut list = r2.bucket.list_objects_v2(Some(&r2.creds));
            list.with_prefix(prefix.as_str());
            if let Some(t) = &token {
                list.with_continuation_token(t.clone());
            }
            let res = ctx
                .http
                .get(list.sign(SIGNED))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| e.without_url())?
                .text()
                .await
                .map_err(|e| e.without_url())?;
            let page = ListObjectsV2::parse_response(&res)?;
            for o in page.contents {
                let Some(stamp) = o.key.strip_prefix(&prefix).and_then(|k| k.strip_suffix(".tar.gz")) else { continue };
                let Ok(t) = chrono::NaiveDateTime::parse_from_str(stamp, TIME) else { continue };
                out.push(Snapshot { id: format!("{tier}/{stamp}"), time: t.and_utc().to_rfc3339(), size: o.size });
            }
            match page.next_continuation_token {
                Some(t) => token = Some(t),
                None => break,
            }
        }
    }
    out.sort_by(|a, b| b.time.cmp(&a.time));
    Ok(out)
}

/// Replace the app's volumes with a snapshot, without ever leaving them half restored:
///
/// 1. Download the snapshot and check it reads as a whole archive, while the app keeps running.
/// 2. Stop the app and upload its current volumes as a new daily backup, so the restore can be undone.
/// 3. Unpack into a staging folder, and only then swap each volume's contents.
pub async fn restore(ctx: &Ctx, repo: &BackupRepo, name: &str, snapshot: &str) -> Result<()> {
    let Some((tier, stamp)) = snapshot
        .split_once('/')
        .filter(|(t, s)| TIERS.contains(t) && chrono::NaiveDateTime::parse_from_str(s, TIME).is_ok())
    else {
        bail!("bad snapshot id");
    };
    let cur = ctx.app(name, |s| s.current.clone()).context("app is not deployed")?;
    ctx.log_clear(name);
    let config = ctx.config().context("the infra repo is not loaded")?;
    let r2 = crate::tunnel::r2(ctx, &config, repo).await?;
    let key = format!("{}{tier}/{name}/{stamp}.tar.gz", repo.prefix);
    let file = staging(ctx, &format!("{name}.restore.tar.gz"))?;
    let before = staging(ctx, &format!("{name}.tar.gz"))?;
    let result = async {
        ctx.log(name, format!("downloading {key}"));
        download(ctx, &r2, &key, &file).await?;
        ctx.log(name, "checking the archive");
        let mut check = helper(&[], "tar -tz > /dev/null");
        check.stdin(Stdio::from(std::fs::File::open(&file)?));
        docker::must(check, |l| ctx.log(name, l)).await.context("the snapshot is not a readable archive")?;

        let vols = docker::volumes(name).await?;
        ctx.log(name, format!("stopping {name}"));
        docker::must(compose(name, &cur, &["stop"]), |l| ctx.log(name, l)).await?;
        let swapped = async {
            let undo = key_now(repo, name);
            ctx.log(name, format!("saving the current data to {undo}"));
            archive(ctx, name, &vols, &before, false).await?;
            upload_file(ctx, &r2, &undo, &before).await.context("saving the current data")?;

            ctx.log(name, format!("restoring {key}"));
            let mounts: Vec<String> = vols.iter().map(|v| format!("{v}:/volumes/{v}")).collect();
            let script = r#"set -e
mkdir /staging
tar -xz --numeric-owner -C /staging
for v in /volumes/*/; do
  n=$(basename "$v")
  if [ -d "/staging/$n" ]; then
    find "$v" -mindepth 1 -delete
    cp -a "/staging/$n/." "$v"
  else
    echo "$n is not in the snapshot, left as it was"
  fi
done"#;
            let mut restore = helper(&mounts, script);
            restore.stdin(Stdio::from(std::fs::File::open(&file)?));
            docker::must(restore, |l| ctx.log(name, l)).await.context("restoring")
        }
        .await;
        docker::must(compose(name, &cur, &["start"]), |l| ctx.log(name, l)).await?;
        swapped
    }
    .await;
    let _ = tokio::fs::remove_file(&file).await;
    let _ = tokio::fs::remove_file(&before).await;
    result?;
    ctx.log(name, "restored");
    Ok(())
}

/// A daily key for a backup made now, outside the schedule.
fn key_now(repo: &BackupRepo, name: &str) -> String {
    key(repo, "daily", name, Utc::now())
}

async fn download(ctx: &Ctx, r2: &R2, key: &str, file: &Path) -> Result<()> {
    let url = r2.bucket.get_object(Some(&r2.creds), key).sign(SIGNED);
    let mut res = ctx
        .http
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.without_url())
        .with_context(|| format!("downloading {key}"))?;
    let out = tokio::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(file).await?;
    let mut out = tokio::io::BufWriter::new(out);
    while let Some(chunk) = res.chunk().await.map_err(|e| e.without_url())? {
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn tiers() {
        let keep = Keep::default();
        let first = Local.with_ymd_and_hms(2026, 11, 1, 3, 0, 0).unwrap(); // a Sunday
        assert_eq!(tier(&keep, first, false), "monthly");
        assert_eq!(tier(&keep, first, true), "daily");
        assert_eq!(tier(&Keep { monthly: 0, ..keep.clone() }, first, false), "weekly");
        assert_eq!(tier(&keep, Local.with_ymd_and_hms(2026, 11, 8, 3, 0, 0).unwrap(), false), "weekly");
        assert_eq!(tier(&keep, Local.with_ymd_and_hms(2026, 11, 9, 3, 0, 0).unwrap(), false), "daily");
    }
}
