//! Shared state: what is saved to disk, plus live status for the dashboard.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, broadcast, watch};

use crate::config::{Config, Env};
use crate::sched::Scheduler;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Release {
    pub rev: String,
    pub commit: Option<String>,
    #[serde(default)]
    pub source: Option<crate::commits::Repository>,
    /// Infra repo commit the release was deployed from.
    #[serde(default)]
    pub infra: Option<String>,
    /// Build folder with the source, Compose overrides and the encrypted environment.
    pub dir: PathBuf,
    pub compose: PathBuf,
    pub at: i64,
    #[serde(default)]
    pub domains: Option<Vec<crate::config::Domain>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    pub current: Option<Release>,
    pub active_deployment: Option<String>,
    pub rollback_hold: bool,
    pub pending_deployment: Option<crate::history::Deployment>,
    pub pending_restore: Option<crate::backup::PendingRestore>,
    /// A rev that failed to deploy. Reconcile skips it until the rev changes, an operator requests
    /// a sync, or a retry is due.
    pub failed: Option<String>,
    pub retry: Option<Retry>,
    pub error: Option<String>,
    pub backup: Option<Outcome>,
    pub images: Option<Outcome>,
    /// Image ids that failed after an update, by service, so the next check does not retry them.
    pub bad_images: BTreeMap<String, String>,
}

/// Retries of a deploy that failed before it touched the running containers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Retry {
    pub attempts: u32,
    /// When to try again. `None` once the attempts are used up.
    pub at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub at: i64,
    pub ok: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tunnel {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub account: String,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DnsRecord {
    pub zone: String,
    pub id: String,
    pub name: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub apps: BTreeMap<String, AppState>,
    pub infra_applied: Option<AppliedInfra>,
    pub tunnel: Option<Tunnel>,
    /// DNS records Automata created, so it can delete the ones no longer used.
    pub dns: Vec<DnsRecord>,
    /// Hash of the ingress and DNS set last pushed to Cloudflare.
    pub routes: Option<String>,
    pub route_specs: Option<Vec<crate::tunnel::Route>>,
    pub managed_access: BTreeMap<String, crate::access::managed::Owned>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppliedInfra {
    pub commit: Option<String>,
    pub at: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Infra {
    pub commit: Option<String>,
    pub error: Option<String>,
    pub synced_at: Option<i64>,
    pub syncing: bool,
    pub requested: u64,
    pub completed: u64,
    pub result: Option<bool>,
    pub access_blocked: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SelfStatus {
    pub version: &'static str,
    pub latest: Option<String>,
    pub error: Option<String>,
    /// `error` is about installing a release, not only about looking for one.
    #[serde(skip)]
    pub install_failed: bool,
    #[serde(skip)]
    pub release_cache: crate::selfupdate::ReleaseCache,
}

#[derive(Clone, Debug)]
pub enum LogEvent {
    Line(String),
    Clear,
}

struct Log {
    lines: VecDeque<String>,
    tx: broadcast::Sender<LogEvent>,
}

struct Busy {
    count: usize,
    at: i64,
    label: String,
}

pub struct Ctx {
    pub env: Env,
    pub http: reqwest::Client,
    pub commits: crate::commits::Catalog,
    #[cfg(test)]
    pub cloudflare_test_origin: Option<String>,
    state: Mutex<State>,
    state_path: PathBuf,
    write: tokio::sync::Mutex<()>,
    pub config: RwLock<Option<Arc<Config>>>,
    pub infra: Mutex<Infra>,
    pub tunnel_error: Mutex<Option<String>>,
    /// When the routes were last compared with what Cloudflare has.
    pub routes_checked: Mutex<Option<std::time::Instant>>,
    /// Failed attempts to recreate an app's missing containers, and when to try again.
    pub repairs: Mutex<HashMap<String, Retry>>,
    /// Held while looking for new images, so checks do not pile up.
    pub image_check: tokio::sync::Mutex<()>,
    /// What the registry checks have already dealt with.
    pub registry: Mutex<crate::images::Watch>,
    /// The last commit seen on each branch, by `owner/repo#branch`.
    pub heads: Mutex<HashMap<String, String>>,
    /// S3 credentials for R2, derived from the Cloudflare token it was made from.
    pub r2: tokio::sync::Mutex<Option<(String, crate::tunnel::R2)>>,
    pub self_status: Mutex<SelfStatus>,
    pub self_update_check: tokio::sync::Mutex<()>,
    pub access: crate::access::Access,
    /// Problems that are not a failed deploy, like an unreachable source repo.
    pub problems: Mutex<HashMap<String, String>>,
    busy: Mutex<HashMap<String, Busy>>,
    queue: tokio::sync::Mutex<()>,
    logs: Mutex<HashMap<String, Log>>,
    pub changed: watch::Sender<u64>,
    pub wake: Notify,
    pub scheduler: Scheduler,
    pub operations: crate::operations::Operations,
    app_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub job_slots: Arc<tokio::sync::Semaphore>,
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Ctx {
    pub fn new(env: Env) -> Result<Arc<Ctx>> {
        std::fs::create_dir_all(&env.data)?;
        // state.json holds the tunnel token, and builds/ holds each app's private environment.
        std::fs::set_permissions(&env.data, std::fs::Permissions::from_mode(0o700))?;
        let state_path = env.data.join("state.json");
        let mut state = load_state(&state_path)?;
        let operations = crate::operations::Operations::open(&env.data.join("operations.sqlite"))?;
        // Without its history entry, a running release could be neither rolled back nor run jobs.
        // Clearing the reference records it again.
        for (name, app) in &mut state.apps {
            if let Some(id) = &app.active_deployment
                && operations.deployment(name, id)?.is_none()
            {
                app.active_deployment = None;
            }
        }
        Ok(Arc::new(Ctx {
            http: reqwest::Client::builder()
                .user_agent(concat!("automata/", env!("CARGO_PKG_VERSION")))
                // Servers drop idle keep-alive connections after a while. Dropping ours first means
                // a sync every few minutes does not reuse one that is already closed.
                .pool_idle_timeout(Duration::from_secs(20))
                .connect_timeout(Duration::from_secs(20))
                .build()?,
            commits: crate::commits::Catalog::open(&env.data),
            env,
            #[cfg(test)]
            cloudflare_test_origin: None,
            state: Mutex::new(state),
            state_path,
            write: tokio::sync::Mutex::new(()),
            config: RwLock::new(None),
            infra: Mutex::default(),
            tunnel_error: Mutex::default(),
            routes_checked: Mutex::default(),
            repairs: Mutex::default(),
            image_check: tokio::sync::Mutex::new(()),
            registry: Mutex::default(),
            heads: Mutex::default(),
            r2: tokio::sync::Mutex::default(),
            self_status: Mutex::new(SelfStatus { version: env!("CARGO_PKG_VERSION"), ..Default::default() }),
            self_update_check: tokio::sync::Mutex::new(()),
            access: Default::default(),
            problems: Mutex::default(),
            busy: Mutex::default(),
            queue: tokio::sync::Mutex::new(()),
            logs: Mutex::default(),
            changed: watch::channel(0).0,
            wake: Notify::new(),
            scheduler: Scheduler::default(),
            operations,
            app_locks: Mutex::default(),
            job_slots: Arc::new(tokio::sync::Semaphore::new(crate::jobs::MAX_CONCURRENT)),
        }))
    }

    pub fn config(&self) -> Option<Arc<Config>> {
        self.config.read().unwrap().clone()
    }

    /// Read or change the saved state. Call `save` after changing it.
    pub fn state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }

    pub fn app<R>(&self, name: &str, f: impl FnOnce(&mut AppState) -> R) -> R {
        self.state(|s| f(s.apps.entry(name.into()).or_default()))
    }

    pub async fn save(&self) {
        self.save_state().await;
    }

    pub async fn save_state(&self) -> bool {
        let _w = self.write.lock().await;
        let json = self.state(|s| serde_json::to_vec_pretty(s)).expect("state serializes");
        let path = self.state_path.clone();
        let res = tokio::task::spawn_blocking(move || replace_file(&path, &json))
            .await
            .unwrap_or_else(|error| Err(std::io::Error::other(error)));
        if let Err(e) = &res {
            tracing::error!("saving state: {e}");
        }
        self.changed();
        res.is_ok()
    }

    /// Tell dashboards something changed.
    pub fn changed(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    pub fn reconcile(&self) {
        self.wake.notify_one();
    }

    pub fn busy(&self, name: &str) -> Option<String> {
        self.busy_task(name)
            .map(|(label, _)| label)
            .or_else(|| self.restore_pending(name).then(|| "Restore recovery required".into()))
    }

    pub fn busy_task(&self, name: &str) -> Option<(String, i64)> {
        self.busy.lock().unwrap().get(name).map(|busy| (busy.label.clone(), busy.at))
    }

    pub fn restore_pending(&self, name: &str) -> bool {
        self.state(|s| s.apps.get(name).is_some_and(|a| a.pending_restore.is_some()))
    }

    fn reserve(&self, name: &str, label: &str, exclusive: bool) -> bool {
        if exclusive && self.restore_pending(name) {
            return false;
        }
        let mut busy = self.busy.lock().unwrap();
        if exclusive && busy.contains_key(name) {
            return false;
        }
        busy.entry(name.into())
            .or_insert_with(|| Busy { count: 0, at: now_ms(), label: format!("{label} queued") })
            .count += 1;
        drop(busy);
        self.changed();
        true
    }

    /// Run tasks one at a time, so builds and backups never compete on a small host.
    pub async fn queue<T>(&self, name: &str, label: &str, task: impl Future<Output = T>) -> T {
        self.reserve(name, label, false);
        self.run_reserved(name, label, true, task).await
    }

    /// Reserve an app before returning an accepted response to a dashboard action.
    pub fn dispatch<F, T>(
        self: &Arc<Self>,
        name: String,
        kind: &str,
        label: &'static str,
        task: F,
    ) -> Result<Option<i64>>
    where
        F: FnOnce(Arc<Self>, String) -> T,
        T: Future<Output = Result<()>> + Send + 'static,
    {
        if !self.reserve(&name, label, true) {
            return Ok(None);
        }
        let id = match self.operations.start_operation(kind, Some(&name), None) {
            Ok(id) => id,
            Err(error) => {
                self.release_reservation(&name);
                return Err(error);
            }
        };
        let task = task(self.clone(), name.clone());
        let ctx = self.clone();
        tokio::spawn(async move {
            ctx.run_reserved(&name, label, true, async {
                ctx.log_clear(&name);
                if let Err(error) = ctx.operations.mark_operation_running(id) {
                    tracing::error!("recording operation {id}: {error:#}");
                }
                let result = task.await;
                if let Err(error) = &result {
                    ctx.log(&name, format!("failed: {error:#}"));
                }
                let logs = ctx.log_tail(&name, 48 * 1024).join("\n");
                if let Err(error) = ctx.operations.finish_operation(id, result.is_ok(), &logs) {
                    tracing::error!("recording operation {id}: {error:#}");
                }
            })
            .await
        });
        Ok(Some(id))
    }

    /// Start a task for an app without waiting for it, unless the app already has one, so a long
    /// build never holds up the sync loop. The task returns whether the loop should look again as
    /// soon as it finishes; after a failure it should not, or it would start it again at once.
    pub fn spawn<F, T>(self: &Arc<Self>, name: &str, label: &'static str, task: F)
    where
        F: FnOnce(Arc<Self>, String) -> T,
        T: Future<Output = bool> + Send + 'static,
    {
        if !self.reserve(name, label, true) {
            return;
        }
        let name = name.to_string();
        let task = task(self.clone(), name.clone());
        let ctx = self.clone();
        tokio::spawn(async move {
            if ctx.run_reserved(&name, label, true, task).await {
                ctx.reconcile();
            }
        });
    }

    /// Whether any task is queued or running.
    pub fn any_busy(&self) -> bool {
        !self.busy.lock().unwrap().is_empty()
    }

    pub fn dispatch_job(self: &Arc<Self>, run: crate::operations::Pending) {
        let Ok(slot) = self.job_slots.clone().try_acquire_owned() else { return };
        if !self.reserve(&run.app, "job", true) {
            return;
        }
        let ctx = self.clone();
        tokio::spawn(async move {
            let _slot = slot;
            ctx.run_reserved(&run.app.clone(), "job", false, crate::jobs::execute(&ctx, run)).await;
        });
    }

    async fn run_reserved<T>(&self, name: &str, label: &str, heavy: bool, task: impl Future<Output = T>) -> T {
        let app = self.app_locks.lock().unwrap().entry(name.into()).or_default().clone();
        let _app = app.lock().await;
        let _turn = if heavy { Some(self.queue.lock().await) } else { None };
        {
            let mut busy = self.busy.lock().unwrap();
            let task = busy.get_mut(name).unwrap();
            if task.label != format!("{label} queued") {
                task.at = now_ms();
            }
            task.label = label.into();
        }
        self.changed();
        let out = task.await;
        self.release_reservation(name);
        if !heavy {
            self.reconcile();
        }
        out
    }

    fn release_reservation(&self, name: &str) {
        let mut busy = self.busy.lock().unwrap();
        let item = busy.get_mut(name).unwrap();
        item.count -= 1;
        if item.count == 0 {
            busy.remove(name);
        } else {
            item.label = "task queued".into();
        }
        drop(busy);
        self.changed();
    }

    pub fn log(&self, name: &str, line: impl Into<String>) {
        let line = line.into();
        let mut logs = self.logs.lock().unwrap();
        let log = logs.entry(name.into()).or_insert_with(new_log);
        if log.lines.len() >= 2000 {
            log.lines.pop_front();
        }
        log.lines.push_back(line.clone());
        let _ = log.tx.send(LogEvent::Line(line));
    }

    pub fn log_clear(&self, name: &str) {
        let mut logs = self.logs.lock().unwrap();
        let log = logs.entry(name.into()).or_insert_with(new_log);
        log.lines.clear();
        let _ = log.tx.send(LogEvent::Clear);
    }

    /// The lines so far, and a receiver for what comes next.
    pub fn log_follow(&self, name: &str) -> (Vec<String>, broadcast::Receiver<LogEvent>) {
        let mut logs = self.logs.lock().unwrap();
        let log = logs.entry(name.into()).or_insert_with(new_log);
        (log.lines.iter().cloned().collect(), log.tx.subscribe())
    }

    pub fn log_tail(&self, name: &str, max_bytes: usize) -> Vec<String> {
        let logs = self.logs.lock().unwrap();
        let Some(log) = logs.get(name) else { return Vec::new() };
        let mut left = max_bytes;
        let mut lines = Vec::new();
        for line in log.lines.iter().rev() {
            if left == 0 {
                break;
            }
            let mut start = line.len().saturating_sub(left - 1);
            while !line.is_char_boundary(start) {
                start += 1;
            }
            lines.push(line[start..].to_string());
            left -= line.len() - start + 1;
        }
        lines.reverse();
        lines
    }

    pub fn builds(&self, name: &str) -> PathBuf {
        self.env.data.join("builds").join(name)
    }

    pub fn data(&self) -> &Path {
        &self.env.data
    }
}

/// Only a missing file means a new host. Starting empty after any other error would overwrite the
/// tunnel, DNS and Access ownership records at the next save.
fn load_state(path: &Path) -> Result<State> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Replace a private file so that a crash or power cut leaves the old or the new contents.
pub fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    let tmp = PathBuf::from(name);
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::File::open(parent)?.sync_all()
}

/// Write a file only root can read, whatever the umask.
pub async fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut f = tokio::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path).await?;
    // `mode` only applies to new files.
    f.set_permissions(std::fs::Permissions::from_mode(0o600)).await?;
    f.write_all(bytes).await?;
    f.flush().await
}

fn new_log() -> Log {
    Log { lines: VecDeque::new(), tx: broadcast::channel(512).0 }
}
