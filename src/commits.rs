//! Commit subjects for dashboard reads. GitHub availability does not affect deployment.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};

use crate::config::App;
use crate::ctx::{Ctx, write_private};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Repository {
    pub repo: String,
    pub branch: Option<String>,
}

impl Repository {
    pub fn app(app: &App) -> Option<Self> {
        let source = app.source.as_ref()?;
        Some(Self { repo: source.github.clone(), branch: source.commit.is_none().then(|| source.branch.clone()) })
    }

    pub fn infra(spec: &str) -> Option<Self> {
        if spec.starts_with(['/', '.']) {
            return None;
        }
        let (repo, branch) = spec.split_once('#').unwrap_or((spec, "main"));
        Some(Self { repo: repo.into(), branch: Some(branch.into()) })
    }

    fn key(&self, sha: &str) -> String {
        format!("{}@{sha}", self.repo.to_ascii_lowercase())
    }

    /// Names the last change to an app's folder as of a commit.
    fn app_key(&self, sha: &str, app: &str) -> String {
        format!("{}:apps/{app}", self.key(sha))
    }

    /// The repository an image says it was built from.
    pub fn from_url(url: &str) -> Option<Self> {
        let repo = url.trim().strip_prefix("https://github.com/")?.trim_end_matches('/').trim_end_matches(".git");
        let valid = repo.split('/').count() == 2
            && repo
                .split('/')
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)));
        valid.then(|| Self { repo: repo.into(), branch: None })
    }
}

#[derive(Serialize)]
pub struct Commit<'a> {
    #[serde(flatten)]
    repository: &'a Repository,
    sha: String,
    pub subject: Option<String>,
}

/// A commit as GitHub describes it.
#[derive(Clone, Deserialize, Serialize)]
struct Known {
    sha: String,
    subject: String,
}

#[derive(Default)]
pub struct Catalog {
    subjects: RwLock<BTreeMap<String, Known>>,
    revision: AtomicU64,
}

impl Catalog {
    pub fn open(data: &Path) -> Self {
        let subjects = std::fs::read(data.join("commit-subjects.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self { subjects: RwLock::new(subjects), revision: AtomicU64::default() }
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub fn describe<'a>(&self, repo: Option<&'a Repository>, sha: Option<&str>) -> Option<Commit<'a>> {
        let (repository, sha) = (repo?, sha?);
        let subject = self.subjects.read().unwrap().get(&repository.key(sha)).map(|known| known.subject.clone());
        Some(Commit { repository, sha: sha.into(), subject })
    }

    /// The last change to an app's folder as of an infra commit, which is usually about another app.
    pub fn describe_app<'a>(&self, repo: Option<&'a Repository>, sha: Option<&str>, app: &str) -> Option<Commit<'a>> {
        let (repository, sha) = (repo?, sha?);
        let known = self.subjects.read().unwrap().get(&repository.app_key(sha, app)).cloned();
        let (sha, subject) = known.map_or_else(|| (sha.into(), None), |known| (known.sha, Some(known.subject)));
        Some(Commit { repository, sha, subject })
    }
}

pub async fn run(ctx: Arc<Ctx>) {
    let cache = ctx.data().join("commit-subjects.json");
    let infra = Repository::infra(&ctx.env.infra);
    let mut retry = BTreeMap::new();
    let pause_until = AtomicU64::new(0);
    let mut interval = tokio::time::interval(Duration::from_secs(20));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        if pause_until.load(Ordering::Relaxed) > unix_seconds() {
            continue;
        }
        let Some(config) = ctx.config() else { continue };
        let mut refs = Vec::new();
        let mut seen = BTreeSet::new();
        let mut add = |repo: Option<&Repository>, sha: Option<&str>, app: Option<&str>| {
            let (Some(repo), Some(sha)) = (repo, sha) else { return };
            if sha.len() != 40 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
                return;
            }
            let key = app.map_or_else(|| repo.key(sha), |app| repo.app_key(sha, app));
            if seen.insert(key.clone()) {
                refs.push((key, repo.repo.clone(), sha.to_owned(), app.map(str::to_owned)));
            }
        };
        let desired = ctx.infra.lock().unwrap().commit.clone();
        add(infra.as_ref(), desired.as_deref(), None);
        ctx.state(|state| {
            add(infra.as_ref(), state.infra_applied.as_ref().and_then(|a| a.commit.as_deref()), None);
            for app in &config.apps {
                let Some(current) = state.apps.get(&app.name).and_then(|s| s.current.as_ref()) else { continue };
                let configured = Repository::app(app);
                add(current.source.as_ref().or(configured.as_ref()), current.commit.as_deref(), None);
                add(infra.as_ref(), current.infra.as_deref(), Some(&app.name));
            }
        });
        for app in &config.apps {
            let configured = Repository::app(app);
            for entry in crate::history::list(&ctx, &app.name) {
                add(entry.source.as_ref().or(configured.as_ref()), entry.commit.as_deref(), None);
                add(infra.as_ref(), entry.infra.as_deref(), Some(&app.name));
                for info in entry.image_info.values() {
                    add(info.source.as_ref(), info.revision.as_deref(), None);
                }
            }
        }
        let now = Instant::now();
        retry.retain(|key, until| *until > now && seen.contains(key));
        let pending = {
            let cached = ctx.commits.subjects.read().unwrap();
            refs.into_iter()
                .filter(|(key, ..)| !cached.contains_key(key) && !retry.contains_key(key))
                .take(12)
                .collect::<Vec<_>>()
        };
        let results = stream::iter(pending)
            .map(|(key, repo, sha, app)| {
                let (ctx, pause_until) = (&ctx, &pause_until);
                async move {
                    let result = if pause_until.load(Ordering::Relaxed) <= unix_seconds() {
                        Some(look_up(ctx, &repo, &sha, app.as_deref(), pause_until).await)
                    } else {
                        None
                    };
                    (key, result)
                }
            })
            .buffer_unordered(4)
            .collect::<Vec<_>>()
            .await;
        let changed = {
            let mut cached = ctx.commits.subjects.write().unwrap();
            let previous = cached.len();
            cached.retain(|key, _| seen.contains(key));
            let mut changed = cached.len() != previous;
            for (key, result) in results {
                let Some(result) = result else { continue };
                match result {
                    Ok(subject) => {
                        cached.insert(key, subject);
                        changed = true;
                    }
                    Err(_) => {
                        retry.insert(key, Instant::now() + Duration::from_secs(900));
                    }
                }
            }
            changed.then(|| serde_json::to_vec(&*cached).expect("commit subjects serialize"))
        };
        if let Some(bytes) = changed {
            let temp = cache.with_extension("tmp");
            if let Err(error) = async {
                write_private(&temp, &bytes).await?;
                tokio::fs::rename(temp, &cache).await
            }
            .await
            {
                tracing::warn!("saving commit subjects: {error}");
            }
            ctx.commits.revision.fetch_add(1, Ordering::Relaxed);
            ctx.changed();
        }
    }
}

fn unix_seconds() -> u64 {
    (crate::ctx::now_ms() / 1000).max(0) as u64
}

async fn look_up(
    ctx: &Ctx,
    repo: &str,
    sha: &str,
    app: Option<&str>,
    pause_until: &AtomicU64,
) -> anyhow::Result<Known> {
    #[derive(Deserialize)]
    struct Details {
        message: String,
    }
    #[derive(Deserialize)]
    struct Response {
        sha: String,
        commit: Details,
    }
    let commits = format!("https://api.github.com/repos/{repo}/commits");
    let url = match app {
        Some(app) => format!("{commits}?sha={sha}&path=apps/{app}&per_page=1"),
        None => format!("{commits}/{sha}"),
    };
    let mut request = ctx.http.get(url).header("accept", "application/vnd.github+json").timeout(Duration::from_secs(8));
    if let Some(token) = &ctx.env.github_token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await?;
    let header = |name| response.headers().get(name)?.to_str().ok()?.parse::<u64>().ok();
    let now = unix_seconds();
    if let Some(delay) = header("retry-after") {
        pause_until.fetch_max(now.saturating_add(delay), Ordering::Relaxed);
    } else if header("x-ratelimit-remaining").is_some_and(|left| left <= 25) {
        // Keep a reserve for GitHub archive downloads used by reconciliation.
        pause_until.fetch_max(header("x-ratelimit-reset").unwrap_or(now + 60), Ordering::Relaxed);
    } else if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        pause_until.fetch_max(now + 60, Ordering::Relaxed);
    }
    let response = response.error_for_status()?;
    let found = match app {
        Some(_) => response.json::<Vec<Response>>().await?.into_iter().next(),
        None => Some(response.json::<Response>().await?),
    };
    let found = found.unwrap_or(Response { sha: sha.into(), commit: Details { message: String::new() } });
    let subject = found.commit.message.lines().next().unwrap_or("").trim().chars().take(240).collect();
    Ok(Known { sha: found.sha, subject })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_infra_commit_is_described_by_what_it_did_to_the_app() {
        let catalog = Catalog::default();
        let repo = Repository { repo: "Me/infra".into(), branch: None };
        let known = |sha: &str, subject: &str| Known { sha: sha.into(), subject: subject.into() };
        catalog.subjects.write().unwrap().extend([
            (repo.key("head"), known("head", "change mailflow")),
            (repo.app_key("head", "moonlit"), known("older", "change moonlit")),
        ]);
        let commit = catalog.describe_app(Some(&repo), Some("head"), "moonlit").unwrap();
        assert_eq!((commit.sha.as_str(), commit.subject.as_deref()), ("older", Some("change moonlit")));
        let unknown = catalog.describe_app(Some(&repo), Some("head"), "usagi").unwrap();
        assert_eq!((unknown.sha.as_str(), unknown.subject), ("head", None), "never another app's change");

        assert_eq!(Repository::from_url("https://github.com/a/b.git").unwrap().repo, "a/b");
        assert!(Repository::from_url("https://gitlab.com/a/b").is_none());
        assert!(Repository::from_url("https://github.com/a/b?x=/y").is_none());
    }
}
