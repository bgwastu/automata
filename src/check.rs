//! `automata check`: everything about an infra repo that can be known before it is deployed.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::config::{self, App};
use crate::ctx::Ctx;
use crate::{deploy, docker, git, reconcile, secrets};

pub struct Options {
    /// A folder, or `owner/repo[#branch]` on GitHub.
    pub target: String,
    pub require_secrets: bool,
    /// Fail on anything that could not be verified.
    pub deploy: bool,
}

/// Private scratch state, so checking never touches the service's data.
struct Scratch {
    dir: PathBuf,
    ctx: Arc<Ctx>,
}

impl Scratch {
    fn new() -> Result<Self> {
        use ring::rand::SecureRandom;
        use std::os::unix::fs::DirBuilderExt;
        let mut suffix = [0u8; 12];
        ring::rand::SystemRandom::new()
            .fill(&mut suffix)
            .map_err(|_| anyhow::anyhow!("cannot allocate a scratch directory"))?;
        let dir = std::env::temp_dir().join(format!("automata-check-{}", hex::encode(suffix)));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let env = config::Env {
            data: dir.join("data"),
            infra: String::new(),
            github_token: std::env::var("GITHUB_TOKEN").ok().filter(|s| !s.is_empty()),
            port: 0,
            release_repo: String::new(),
        };
        match Ctx::new(env) {
            Ok(ctx) => Ok(Self { dir, ctx }),
            Err(error) => {
                let _ = std::fs::remove_dir_all(dir);
                Err(error)
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The folder to check, downloading it first when `target` names a GitHub repo.
async fn folder(scratch: &Scratch, target: &str) -> Result<PathBuf> {
    let path = Path::new(target);
    let (repo, branch) = target.split_once('#').unwrap_or((target, "main"));
    let remote = !target.starts_with(['/', '.']) && repo.split('/').count() == 2;
    if path.exists() || !remote {
        return Ok(path.to_path_buf());
    }
    let commit = git::head(&scratch.ctx, repo, branch).await?;
    println!("Checking {repo} at {}", &commit[..7]);
    let dir = scratch.dir.join("infra");
    git::download(&scratch.ctx, repo, &commit, &dir).await?;
    Ok(dir)
}

pub async fn run(options: Options) -> Result<()> {
    let scratch = Scratch::new()?;
    let dir = folder(&scratch, &options.target).await?;
    let passphrase = std::env::var(secrets::PASSPHRASE_ENV).is_ok_and(|v| !v.is_empty());
    let decrypt = options.require_secrets || options.deploy || passphrase;
    let config = match config::load_checked(&dir, decrypt) {
        Ok(config) => config,
        Err(error) => {
            annotate("error", &dir, "automata.yml", &format!("{error:#}"));
            return Err(error);
        }
    };
    let compose = options.deploy || docker::output(docker::docker(["compose", "version"])).await.is_ok();
    println!(
        "dashboard: {} (auth: {:?})",
        config.dashboard.domain.as_deref().unwrap_or("local only"),
        config.dashboard.auth
    );

    let mut failures = 0;
    for app in &config.apps {
        let file = format!("apps/{}/automata.yml", app.name);
        let mut note = String::new();
        if compose {
            match check_app(&scratch.ctx, app, decrypt).await {
                Ok(()) => {}
                // A check without the right token cannot read a private source repo.
                Err(error) if !options.deploy && app.source.is_some() && unreadable(&error) => {
                    note = " (Compose not checked: cannot read the source repo)".into();
                    annotate("warning", &dir, &file, &format!("{error:#}; set GITHUB_TOKEN to check it"));
                }
                Err(error) => {
                    println!("FAIL {}: {error:#}", app.name);
                    annotate("error", &dir, &file, &format!("{error:#}"));
                    failures += 1;
                    continue;
                }
            }
        }
        let hosts: Vec<_> = app.domains.iter().map(|d| d.host.as_str()).collect();
        let hosts = if hosts.is_empty() { "no routes".into() } else { hosts.join(", ") };
        let backup =
            app.backup.as_ref().map(|b| format!(", backup {:?} at {}", b.mode, b.schedule)).unwrap_or_default();
        println!("ok   {}: {hosts}{backup}{note}", app.name);
    }
    for (name, error) in &config.invalid {
        println!("FAIL {name}: {error}");
        annotate("error", &dir, &format!("apps/{name}/automata.yml"), error);
        failures += 1;
    }

    if !compose {
        println!("Compose files were not checked: Docker with the Compose plugin is not available.");
    }
    if !decrypt {
        println!("Secrets were not decrypted. Set {} to verify them too.", secrets::PASSPHRASE_ENV);
    }
    if failures != 0 {
        bail!("{failures} app(s) have errors");
    }
    Ok(())
}

/// Resolve the app's Compose project the way a deployment would.
async fn check_app(ctx: &Ctx, app: &App, decrypt: bool) -> Result<()> {
    let mut app = app.clone();
    if !decrypt {
        // Compose only needs each variable to be set.
        for key in std::mem::take(&mut app.env.encrypted).into_keys() {
            app.env.plain.insert(key, "placeholder".into());
        }
    }
    let target = reconcile::target(ctx, &app, None).await.context("reading the source repo")?;
    let dir = ctx.builds(&app.name).join("check");
    deploy::prepare(ctx, &app, &target, &dir, !decrypt).await?;
    Ok(())
}

fn unreadable(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("not found or no access") || text.contains("HTTP 40")
}

/// Mark the problem on the file in a GitHub Actions run.
fn annotate(level: &str, root: &Path, file: &str, message: &str) {
    if std::env::var_os("GITHUB_ACTIONS").is_none() {
        return;
    }
    let workspace = std::env::var_os("GITHUB_WORKSPACE").map(PathBuf::from).unwrap_or_default();
    let full = std::path::absolute(root.join(file)).unwrap_or_else(|_| root.join(file));
    let file = full.strip_prefix(&workspace).map_or_else(|_| file.to_string(), |p| p.display().to_string());
    println!("{}", annotation(level, &file, message));
}

fn annotation(level: &str, file: &str, message: &str) -> String {
    let line = message
        .split_once(" at line ")
        .and_then(|(_, rest)| rest.split(|c: char| !c.is_ascii_digit()).next())
        .filter(|line| !line.is_empty())
        .map(|line| format!(",line={line}"))
        .unwrap_or_default();
    let message = message.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A");
    format!("::{level} file={file}{line}::{message}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotations_point_at_the_line() {
        assert_eq!(
            annotation("error", "apps/web/automata.yml", "unknown field `x` at line 3 column 1\n50%"),
            "::error file=apps/web/automata.yml,line=3::unknown field `x` at line 3 column 1%0A50%25"
        );
        assert_eq!(annotation("warning", "a", "no position"), "::warning file=a::no position");
    }
}
