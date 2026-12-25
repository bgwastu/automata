//! Volume backups: each run uploads a gzipped tar of the app's volumes to R2 as one object,
//! `<prefix><tier>/<app>/<time>.tar.gz.age`, encrypted with AUTOMATA_PASSWORD. R2 expires each tier
//! by age. A backup is one file that `age -d` and `tar -xz` can read without Automata.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{Datelike, Local, Utc};
use rusty_s3::S3Action;
use rusty_s3::actions::ListObjectsV2;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::config::{App, BackupMode, BackupRepo, Keep};
use crate::ctx::{Ctx, Outcome, Release, now_ms};
use crate::deploy::compose;
use crate::docker::{self, docker};
use crate::tunnel::R2;

const IMAGE: &str = "alpine:3";
/// R2 wants every part but the last to be the same size.
const PART: usize = 16 << 20;
const SIGNED: Duration = Duration::from_secs(3600);
/// Limits for one request, so a stalled transfer cannot hold the queue forever.
const PART_LIMIT: Duration = Duration::from_secs(30 * 60);
const API_LIMIT: Duration = Duration::from_secs(120);
const STALL_LIMIT: Duration = Duration::from_secs(5 * 60);
const TIERS: [&str; 3] = ["daily", "weekly", "monthly"];
const TIME: &str = "%Y%m%dT%H%M%SZ";

/// A throwaway container with the volumes mounted, running `script` at the lowest CPU priority.
fn helper(mounts: &[String], script: &str) -> Command {
    helper_named(mounts, script, None)
}

fn helper_named(mounts: &[String], script: &str, name: Option<&str>) -> Command {
    let mut a: Vec<String> =
        ["run", "--rm", "-i", "--network", "none", "--cpu-shares", "128"].map(String::from).to_vec();
    if let Some(name) = name {
        a.extend(["--name".into(), name.into()]);
    }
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

/// Tar, gzip and encrypt the volumes into `file`. With `pause`, the app's running containers are frozen
/// for the copy, so databases like SQLite are captured at one instant, as after a power cut.
async fn archive(ctx: &Ctx, name: &str, vols: &[String], file: &Path, pause: bool) -> Result<u64> {
    use std::os::unix::fs::OpenOptionsExt;
    let out = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(file)?;
    // Deriving the key takes a moment, which the app need not be paused for.
    let mut out =
        tokio::task::spawn_blocking(move || crate::secrets::encrypt_stream(std::io::BufWriter::new(out))).await??;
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
        let mounts: Vec<String> = vols.iter().map(|v| format!("{v}:/volumes/{v}:ro")).collect();
        let mut child = helper(&mounts, "set -o pipefail; cd /volumes && tar -c . | gzip -6")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        docker::forward(child.stderr.take().unwrap(), tx);
        let mut tar = std::fs::File::from(child.stdout.take().unwrap().into_owned_fd()?);
        let mut copy = tokio::task::spawn_blocking(move || -> Result<u64> {
            let size = std::io::copy(&mut tar, &mut out)?;
            std::io::Write::flush(&mut out.finish()?)?;
            Ok(size)
        });
        let size = tokio::time::timeout(PAUSE_LIMIT, &mut copy).await;
        if size.is_err() {
            // Ends the copy too, since its input closes.
            let _ = child.kill().await;
            let _ = copy.await;
        }
        let status = child.wait().await?;
        while let Ok(l) = rx.try_recv() {
            ctx.log(name, l);
        }
        let size = size.map_err(|_| anyhow::anyhow!("copying the volumes took over 15 minutes"))???;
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
    if ctx.restore_pending(name) {
        return;
    }
    ctx.log_clear(name);
    let file = staging(ctx, &format!("{name}.tar.gz"));
    let result = async {
        let file = file.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let vols = docker::volumes(name).await?;
        let skipped = match uncovered(ctx, name, &vols).await {
            Ok(skipped) => skipped,
            Err(error) => vec![format!("could not check the app's mounts: {error:#}")],
        };
        for item in &skipped {
            ctx.log(name, format!("warning: not backed up: {item}"));
        }
        if vols.is_empty() {
            match skipped.is_empty() {
                true => bail!("app has no volumes to back up"),
                false => bail!("app has no volumes to back up; not covered: {}", skipped.join(", ")),
            }
        }
        let config = ctx.config().context("the infra repo is not loaded")?;
        let r2 = crate::tunnel::r2(ctx, &config, repo, true).await?;
        let mode = app.backup.as_ref().map_or(BackupMode::Pause, |b| b.mode);
        if let Some(hook) = app.backup.as_ref().and_then(|b| b.hook.as_ref()) {
            let service = &hook.service;
            ctx.log(name, format!("running before hook in {service}"));
            let filters = [
                format!("label=com.docker.compose.project={name}"),
                format!("label=com.docker.compose.service={service}"),
            ];
            let ids = docker::output(docker(["ps", "-q", "--filter", &filters[0], "--filter", &filters[1]])).await?;
            let id = ids.split_whitespace().next().with_context(|| format!("service {service} is not running"))?;
            docker::must(docker(["exec", id, "sh", "-c", &hook.command]), |l| ctx.log(name, l))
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
        Ok((!skipped.is_empty()).then(|| format!("Not backed up: {}", skipped.join(", "))))
    }
    .await;
    if let Ok(f) = &file {
        let _ = tokio::fs::remove_file(f).await;
    }
    let outcome = match result {
        Ok(warning) => Outcome { at: now_ms(), ok: true, message: warning },
        Err(e) => {
            ctx.log(name, format!("failed: {e:#}"));
            Outcome { at: now_ms(), ok: false, message: Some(format!("{e:#}")) }
        }
    };
    record_activity(ctx, name, "backup", &outcome);
    ctx.app(name, |s| s.backup = Some(outcome));
    ctx.save().await;
}

/// Data the app writes that a volume backup misses: writable bind mounts, and volumes that
/// Compose did not create for this app.
pub(crate) async fn uncovered(ctx: &Ctx, name: &str, volumes: &[String]) -> Result<Vec<String>> {
    let filter = format!("label=com.docker.compose.project={name}");
    let ids =
        docker::output(docker(["ps", "-aq", "--filter", &filter, "--filter", "label=com.docker.compose.oneoff=False"]))
            .await?;
    if ids.trim().is_empty() {
        return Ok(Vec::new());
    }
    let inspect = docker(["inspect", "-f", "{{json .Mounts}}"].into_iter().chain(ids.split_whitespace()));
    let mut found = std::collections::BTreeSet::new();
    // Files from Git that a relative path mounts live under builds/ and are not app data. Docker
    // may report that folder with or without symlinks in DATA_DIR resolved.
    let builds = std::path::absolute(ctx.builds(name))?;
    let resolved = std::fs::canonicalize(&builds).unwrap_or_else(|_| builds.clone());
    for line in docker::output(inspect).await?.lines() {
        for mount in serde_json::from_str::<Vec<Mount>>(line)? {
            if !Path::new(&mount.source).starts_with(&resolved) {
                found.extend(mount.uncovered(volumes, &builds));
            }
        }
    }
    Ok(found.into_iter().collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Mount {
    #[serde(rename = "Type")]
    kind: String,
    #[serde(default)]
    name: String,
    source: String,
    destination: String,
    #[serde(rename = "RW")]
    rw: bool,
}

impl Mount {
    fn uncovered(&self, volumes: &[String], builds: &Path) -> Option<String> {
        match self.kind.as_str() {
            "volume" if !volumes.contains(&self.name) => {
                let name = if self.name.len() == 64 { "an unnamed volume" } else { &self.name };
                Some(format!("{name} at {}", self.destination))
            }
            "bind" if self.rw && !Path::new(&self.source).starts_with(builds) && !self.source.ends_with(".sock") => {
                Some(format!("bind mount {}", self.source))
            }
            _ => None,
        }
    }
}

pub fn record_activity(ctx: &Ctx, name: &str, kind: &'static str, outcome: &Outcome) {
    if let Err(error) = ctx.operations.record_activity(name, kind, outcome) {
        tracing::error!("recording {kind} for {name}: {error:#}");
    }
}

fn key(repo: &BackupRepo, tier: &str, name: &str, at: chrono::DateTime<Utc>) -> String {
    format!("{}{tier}/{name}/{}.tar.gz.age", repo.prefix, at.format(TIME))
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
            .timeout(PART_LIMIT)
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
        .timeout(API_LIMIT)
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
                .timeout(PART_LIMIT)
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
            .timeout(PART_LIMIT)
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
        let _ = http.delete(url).timeout(API_LIMIT).send().await;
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
    let r2 = crate::tunnel::r2(ctx, &config, repo, false).await?;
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
                .timeout(API_LIMIT)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| e.without_url())?
                .text()
                .await
                .map_err(|e| e.without_url())?;
            let page = ListObjectsV2::parse_response(&res)?;
            for o in page.contents {
                let Some(stamp) = o.key.strip_prefix(&prefix).map(|k| k.trim_end_matches(".age")) else {
                    continue;
                };
                let Some(stamp) = stamp.strip_suffix(".tar.gz") else { continue };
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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PendingRestore {
    release: Release,
    volumes: Vec<String>,
    stage: String,
    undo_ready: bool,
}

pub async fn restore(ctx: &Ctx, repo: &BackupRepo, name: &str, snapshot: &str, test: bool) -> Result<()> {
    let Some((tier, stamp)) = snapshot
        .split_once('/')
        .filter(|(t, s)| TIERS.contains(t) && chrono::NaiveDateTime::parse_from_str(s, TIME).is_ok())
    else {
        bail!("bad snapshot id");
    };
    let release = ctx.app(name, |s| s.current.clone()).context("app is not deployed")?;
    let volumes = docker::volumes(name).await?;
    if volumes.is_empty() {
        bail!("app has no volumes to restore");
    }

    ctx.log_clear(name);
    let config = ctx.config().context("the infra repo is not loaded")?;
    let r2 = crate::tunnel::r2(ctx, &config, repo, false).await?;
    let key = format!("{}{tier}/{name}/{stamp}.tar.gz.age", repo.prefix);
    let file = staging(ctx, &format!("{name}.restore.tar.gz"))?;
    let mut salt = [0u8; 12];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut salt)
        .map_err(|_| anyhow::anyhow!("could not generate a restore volume name"))?;
    let stage = format!("automata-restore-{}", hex::encode(salt));
    let pending = PendingRestore { release, volumes, stage: stage.clone(), undo_ready: false };
    let result = async {
        ctx.log(name, format!("downloading {key}"));
        match download(ctx, &r2, &key, &file).await {
            Err(error) if not_found(&error) => {
                // Backups made by 0.19 and earlier are not encrypted.
                download(ctx, &r2, key.trim_end_matches(".age"), &file).await?;
            }
            result => result?,
        }
        docker::must(docker(["volume", "create", "--label", "automata.restore-stage", &stage]), |_| {}).await?;
        stage_snapshot(ctx, name, &pending, &file, false).await?;
        if test {
            ctx.log(name, "test restore verified in a disposable volume");
            return Ok(());
        }
        apply_restore(ctx, &r2, repo, name, &pending).await
    }
    .await;
    let _ = tokio::fs::remove_file(&file).await;
    if ctx.app(name, |s| s.pending_restore.is_none()) {
        discard(ctx, name, &pending).await;
    }
    result
}

/// Check that the newest backup can be restored.
pub async fn test_latest(ctx: &Ctx, repo: &BackupRepo, name: &str) {
    let result = async {
        let snapshots = snapshots(ctx, repo, name).await?;
        let newest = snapshots.first().context("there is no backup to test")?;
        restore(ctx, repo, name, &newest.id, true).await?;
        anyhow::Ok(newest.id.clone())
    }
    .await;
    let outcome = Outcome {
        at: now_ms(),
        ok: result.is_ok(),
        message: Some(result.unwrap_or_else(|error| format!("{error:#}"))),
    };
    record_activity(ctx, name, "restore_test", &outcome);
    ctx.changed();
}

fn undo_file(ctx: &Ctx, name: &str) -> Result<PathBuf> {
    staging(ctx, &format!("{name}.restore-undo.tar.gz"))
}

async fn stage_snapshot(ctx: &Ctx, name: &str, pending: &PendingRestore, snapshot: &Path, all: bool) -> Result<()> {
    ctx.log(name, "unpacking and checking the staged snapshot");
    // The archive is extracted in a helper that has no live volume mounts.
    let mut check = helper(
        &[format!("{}:/staging", pending.stage)],
        r#"set -e
find /staging -mindepth 1 -delete
tar --numeric-owner -xz -C /staging"#,
    );
    let snapshot = std::fs::File::open(snapshot)?;
    let mut archive = tokio::task::spawn_blocking(move || crate::secrets::decrypt_stream(snapshot)).await??;
    let (reader, mut writer) = std::io::pipe()?;
    check.stdin(Stdio::from(reader));
    let feed = tokio::task::spawn_blocking(move || std::io::copy(&mut archive, &mut writer));
    let extracted = docker::must(check, |l| ctx.log(name, l)).await.context("extracting the snapshot");
    // A damaged archive ends the stream early, so its own error says more than tar's.
    match (feed.await?, extracted) {
        (Err(error), _) if error.kind() != std::io::ErrorKind::BrokenPipe => {
            return Err(error).context("reading the snapshot");
        }
        (_, extracted) => extracted?,
    }
    let mount = format!("{}:/staging:ro", pending.stage);
    let mut scan = helper(
        &[mount],
        r#"for d in /staging/*; do
  if [ -d "$d" ] && [ ! -L "$d" ]; then basename "$d"; fi
done"#,
    );
    scan.stdin(Stdio::null());
    let names = docker::output(scan).await?;
    let count = pending.volumes.iter().filter(|v| names.lines().any(|n| n == v.as_str())).count();
    if count == 0 || (all && count != pending.volumes.len()) {
        bail!("snapshot does not contain the expected app volumes");
    }
    ctx.log(name, format!("staged {count} of {} app volumes", pending.volumes.len()));
    Ok(())
}

async fn replace_staged(ctx: &Ctx, name: &str, pending: &PendingRestore) -> Result<()> {
    let mut mounts = vec![format!("{}:/staging:ro", pending.stage)];
    mounts.extend(pending.volumes.iter().map(|v| format!("{v}:/volumes/{v}")));
    let script = r#"set -e
for v in /volumes/*/; do
  n=$(basename "$v")
  if [ -d "/staging/$n" ] && [ ! -L "/staging/$n" ]; then
    find "$v" -mindepth 1 -delete
    cp -a "/staging/$n/." "$v"
  else
    echo "$n is not in the snapshot, left as it was"
  fi
done"#;
    let copy = format!("{}-copy", pending.stage);
    let mut cmd = helper_named(&mounts, script, Some(&copy));
    cmd.stdin(Stdio::null());
    docker::must(cmd, |l| ctx.log(name, l)).await.context("copying the staged volumes")
}

async fn start_healthy(ctx: &Ctx, name: &str, release: &Release) -> Result<()> {
    docker::must(compose(name, release, &["start"])?, |l| ctx.log(name, l)).await?;
    let ids = docker::output(compose(name, release, &["ps", "--all", "--quiet"])?).await?;
    let ids: Vec<_> = ids.split_whitespace().collect();
    if ids.is_empty() {
        bail!("no containers found after starting the app");
    }
    // Some Compose versions only offer --wait on "up". Inspect the existing
    // containers after "start" so a restore never pulls or creates replacements.
    tokio::time::timeout(Duration::from_secs(180), async {
        let format =
            "{{.State.Status}} {{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}} {{.State.ExitCode}}";
        loop {
            let states =
                docker::output(docker(["inspect", "-f", format].into_iter().chain(ids.iter().copied()))).await?;
            let mut ready = true;
            let mut running = false;
            for state in states.lines() {
                match state.split_whitespace().collect::<Vec<_>>().as_slice() {
                    ["running", "healthy" | "none", _] => running = true,
                    ["running", "starting", _] | ["created" | "restarting", _, _] => ready = false,
                    ["exited", _, "0"] => {}
                    _ => bail!("container failed to start cleanly: {state}"),
                }
            }
            if ready {
                if !running {
                    bail!("no app containers stayed running");
                }
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .context("timed out waiting for the restored app")??;
    crate::deploy::settled(ctx, name).await
}

async fn apply_restore(ctx: &Ctx, r2: &R2, repo: &BackupRepo, name: &str, pending: &PendingRestore) -> Result<()> {
    let undo = undo_file(ctx, name)?;
    ctx.app(name, |s| s.pending_restore = Some(pending.clone()));
    if !ctx.save_state().await {
        ctx.app(name, |s| s.pending_restore = None);
        bail!("could not save the restore recovery record");
    }
    let result = async {
        docker::must(compose(name, &pending.release, &["stop"])?, |l| ctx.log(name, l)).await?;
        ctx.log(name, "saving the original volumes");
        archive(ctx, name, &pending.volumes, &undo, false).await?;
        tokio::fs::File::open(&undo).await?.sync_all().await?;
        let key = key_now(repo, name);
        upload_file(ctx, r2, &key, &undo).await.context("uploading the original volumes")?;
        ctx.app(name, |s| s.pending_restore.as_mut().unwrap().undo_ready = true);
        if !ctx.save_state().await {
            bail!("could not save the restore recovery record");
        }
        replace_staged(ctx, name, pending).await?;
        ctx.log(name, "checking the app with the restored volumes");
        start_healthy(ctx, name, &pending.release).await?;
        clear_pending(ctx, name).await
    }
    .await;
    match result {
        Ok(()) => {
            ctx.log(name, "restored and verified healthy");
            Ok(())
        }
        Err(error) => {
            ctx.log(name, format!("restore failed: {error:#}"));
            match recover_one(ctx, name).await {
                Ok(()) => bail!("{error:#}; original volumes restored"),
                Err(recovery) => {
                    // If the health check of the rewind also failed, keep the app stopped for recovery.
                    let stop = docker::must(compose(name, &pending.release, &["stop"])?, |l| ctx.log(name, l)).await;
                    let stop = stop.err().map(|e| format!("; stopping the app failed: {e:#}")).unwrap_or_default();
                    let message = format!("Restore recovery required: {recovery:#}{stop}");
                    ctx.app(name, |s| s.error = Some(message.clone()));
                    ctx.save().await;
                    bail!("{error:#}; {message}");
                }
            }
        }
    }
}

async fn clear_pending(ctx: &Ctx, name: &str) -> Result<()> {
    let saved = ctx.app(name, |s| s.pending_restore.take());
    if !ctx.save_state().await {
        ctx.app(name, |s| s.pending_restore = saved);
        bail!("could not clear the restore recovery record");
    }
    Ok(())
}

async fn discard(ctx: &Ctx, name: &str, pending: &PendingRestore) {
    let _ = docker::output(docker(["volume", "rm", &pending.stage])).await;
    if let Ok(path) = undo_file(ctx, name) {
        let _ = tokio::fs::remove_file(path).await;
    }
}

async fn recover_one(ctx: &Ctx, name: &str) -> Result<()> {
    let Some(pending) = ctx.app(name, |s| s.pending_restore.clone()) else { return Ok(()) };
    ctx.log(name, "recovering the app after a failed or interrupted restore");
    if pending.undo_ready {
        let label = format!("name=^/{}-copy$", pending.stage);
        let id = docker::output(docker(["ps", "-aq", "--filter", &label])).await?;
        if !id.trim().is_empty() {
            docker::must(docker(["rm", "-f", id.trim()]), |l| ctx.log(name, l)).await?;
        }
        docker::must(compose(name, &pending.release, &["stop"])?, |l| ctx.log(name, l)).await?;
        docker::must(docker(["volume", "create", &pending.stage]), |_| {}).await?;
        stage_snapshot(ctx, name, &pending, &undo_file(ctx, name)?, true).await?;
        replace_staged(ctx, name, &pending).await?;
    }
    start_healthy(ctx, name, &pending.release).await?;
    ctx.app(name, |s| {
        if s.error.as_deref().is_some_and(|message| message.starts_with("Restore recovery required:")) {
            s.error = None;
        }
    });
    clear_pending(ctx, name).await?;
    discard(ctx, name, &pending).await;
    ctx.log(name, "original volumes restored");
    Ok(())
}

pub async fn recover(ctx: &Ctx) {
    let names = ctx.state(|s| {
        s.apps.iter().filter(|(_, a)| a.pending_restore.is_some()).map(|(n, _)| n.clone()).collect::<Vec<_>>()
    });
    if names.is_empty() {
        return;
    }
    for name in names {
        let result = recover_one(ctx, &name).await;
        let message = match result {
            Ok(()) => "Interrupted restore recovered".to_string(),
            Err(error) => {
                tracing::error!("restore recovery for {name}: {error:#}");
                format!("Restore recovery required: {error:#}")
            }
        };
        ctx.app(&name, |s| {
            if s.pending_restore.is_some() {
                s.error = Some(message.clone());
            }
        });
        record_activity(ctx, &name, "restore", &Outcome { at: now_ms(), ok: false, message: Some(message) });
    }
    ctx.save().await;
}

/// A daily key for a backup made now, outside the schedule.
fn key_now(repo: &BackupRepo, name: &str) -> String {
    key(repo, "daily", name, Utc::now())
}

fn not_found(error: &anyhow::Error) -> bool {
    let status = error.downcast_ref::<reqwest::Error>().and_then(reqwest::Error::status);
    status == Some(reqwest::StatusCode::NOT_FOUND)
}

async fn download(ctx: &Ctx, r2: &R2, key: &str, file: &Path) -> Result<()> {
    let url = r2.bucket.get_object(Some(&r2.creds), key).sign(SIGNED);
    let request = ctx.http.get(url).send();
    let mut res = tokio::time::timeout(STALL_LIMIT, request)
        .await
        .context("the download did not start")?
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.without_url())
        .with_context(|| format!("downloading {key}"))?;
    let out = tokio::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(file).await?;
    let mut out = tokio::io::BufWriter::new(out);
    while let Some(chunk) = tokio::time::timeout(STALL_LIMIT, res.chunk())
        .await
        .context("the download stalled")?
        .map_err(|e| e.without_url())?
    {
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[tokio::test]
    #[ignore = "uses disposable Docker containers and volumes"]
    async fn interrupted_restore_reinstates_original_data_and_health() {
        use crate::config::Env;

        let name = format!("automata-restore-fixture-{}-{}", std::process::id(), now_ms());
        let root = std::env::temp_dir().join(&name);
        std::fs::create_dir_all(&root).unwrap();
        let compose_path = root.join("compose.yml");
        std::fs::write(
            &compose_path,
            "services:\n  app:\n    image: alpine:3\n    command: [tail, -f, /dev/null]\n    volumes: [data:/data]\n    healthcheck:\n      test: [CMD, test, -f, /data/healthy]\n      interval: 1s\n      retries: 2\nvolumes: {data: {}}\n",
        ).unwrap();
        let env = || Env {
            data: root.join("state"),
            infra: root.display().to_string(),
            github_token: None,
            port: 0,
            release_repo: String::new(),
        };
        let release = Release {
            rev: "test".into(),
            commit: None,
            source: None,
            infra: None,
            dir: root.clone(),
            compose: compose_path,
            at: 0,
            domains: None,
        };
        std::fs::write(root.join("environment.json"), br#"{"plain":{},"encrypted":{}}"#).unwrap();
        let muted = |_: &str| {};
        let stage = format!("{name}-stage");
        crate::secrets::test_passphrase();
        let result: Result<()> = async {
            let ctx = Ctx::new(env())?;
            docker::must(compose(&name, &release, &["up", "-d"])?, muted).await?;
            docker::must(
                compose(
                    &name,
                    &release,
                    &["exec", "-T", "app", "sh", "-c", "touch /data/healthy; echo original >/data/value"],
                )?,
                muted,
            )
            .await?;
            let volumes = docker::volumes(&name).await?;
            let volume = volumes.first().context("Compose created no volume")?;
            let pending = PendingRestore {
                release: release.clone(),
                volumes: volumes.clone(),
                stage: stage.clone(),
                undo_ready: true,
            };
            docker::must(docker(["volume", "create", &stage]), muted).await?;
            let snapshot = root.join("replacement.tar.gz");
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                std::fs::File::create(&snapshot)?,
                flate2::Compression::default(),
            ));
            let data = b"replacement";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, format!("./{volume}/value"), data.as_slice())?;
            tar.into_inner()?.finish()?;
            stage_snapshot(&ctx, &name, &pending, &snapshot, false).await?;
            let current =
                docker::output(compose(&name, &release, &["exec", "-T", "app", "cat", "/data/value"])?).await?;
            assert_eq!(current.trim(), "original");
            docker::must(compose(&name, &release, &["stop"])?, muted).await?;
            archive(&ctx, &name, &volumes, &undo_file(&ctx, &name)?, false).await?;
            ctx.app(&name, |s| s.pending_restore = Some(pending.clone()));
            assert!(ctx.save_state().await);
            replace_staged(&ctx, &name, &pending).await?;
            let error = start_healthy(&ctx, &name, &release).await.expect_err("the replacement has no health marker");
            assert!(error.to_string().contains("container failed to start cleanly"));
            drop(ctx);

            let ctx = Ctx::new(env())?;
            assert!(ctx.restore_pending(&name));
            recover_one(&ctx, &name).await?;
            assert!(!ctx.restore_pending(&name));
            let current =
                docker::output(compose(&name, &release, &["exec", "-T", "app", "cat", "/data/value"])?).await?;
            assert_eq!(current.trim(), "original");
            Ok(())
        }
        .await;
        if let Ok(command) = compose(&name, &release, &["down", "--volumes"]) {
            let _ = docker::output(command).await;
        }
        let _ = docker::output(docker(["volume", "rm", &stage])).await;
        let _ = std::fs::remove_dir_all(root);
        result.unwrap();
    }

    #[test]
    fn mounts_outside_the_app_volumes_are_reported() {
        let builds = Path::new("/var/lib/automata/builds/web");
        let mount = |kind: &str, name: &str, source: &str, rw| {
            Mount { kind: kind.into(), name: name.into(), source: source.into(), destination: "/d".into(), rw }
                .uncovered(&["web_data".into()], builds)
        };
        assert_eq!(mount("volume", "web_data", "/var/lib/docker/volumes/web_data", true), None);
        assert_eq!(mount("volume", "shared", "/x", true).unwrap(), "shared at /d");
        assert_eq!(mount("volume", &"a".repeat(64), "/x", true).unwrap(), "an unnamed volume at /d");
        assert_eq!(mount("bind", "", "/srv/files", true).unwrap(), "bind mount /srv/files");
        assert_eq!(mount("bind", "", "/srv/files", false), None);
        assert_eq!(mount("bind", "", "/var/run/docker.sock", true), None);
        assert_eq!(mount("bind", "", "/var/lib/automata/builds/web/1/src/config", true), None);
    }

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
