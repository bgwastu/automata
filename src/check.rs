//! `automata check`: everything about an infra repo that can be known before it is deployed.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::config::{self, App};
use crate::ctx::Ctx;
use crate::{deploy, docker, git, reconcile, secrets};

/// Private scratch state, so checking never touches the service's data.
pub struct Scratch {
    dir: PathBuf,
    ctx: Arc<Ctx>,
}

impl Scratch {
    pub fn new() -> Result<Self> {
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
pub async fn folder(scratch: &Scratch, target: &str) -> Result<PathBuf> {
    let path = Path::new(target);
    let (repo, branch) = target.split_once('#').unwrap_or((target, "main"));
    let remote = !target.starts_with(['/', '.']) && repo.split('/').count() == 2;
    if path.exists() || !remote {
        return Ok(path.to_path_buf());
    }
    let commit = git::head(&scratch.ctx, repo, branch).await?;
    eprintln!("Reading {repo} at {}", &commit[..7]);
    let dir = scratch.dir.join(format!("infra-{commit}"));
    git::download(&scratch.ctx, repo, &commit, &dir).await?;
    Ok(dir)
}

/// Check a folder, or `owner/repo[#branch]` on GitHub. `deploy` fails on anything that could not be
/// verified.
pub async fn run(target: &str, deploy: bool) -> Result<()> {
    let scratch = Scratch::new()?;
    let dir = folder(&scratch, target).await?;
    let passphrase = std::env::var(secrets::PASSPHRASE_ENV).is_ok_and(|v| !v.is_empty());
    let decrypt = deploy || passphrase;
    let config = match config::load_checked(&dir, decrypt) {
        Ok(config) => config,
        Err(error) => {
            annotate("error", &dir, "automata.yml", &format!("{error:#}"));
            return Err(error);
        }
    };
    let compose = deploy || docker::output(docker::docker(["compose", "version"])).await.is_ok();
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
                Ok(warnings) => {
                    for warning in warnings {
                        println!("warn {}: {warning}", app.name);
                        annotate("warning", &dir, &file, &warning);
                    }
                }
                // A check without the right token cannot read a private source repo.
                Err(error) if !deploy && app.source.is_some() && unreadable(&error) => {
                    note = " (Compose not checked: cannot read the source repo)".into();
                    annotate("warning", &dir, &file, &format!("{error:#}; set GITHUB_TOKEN to check it"));
                }
                Err(error) => {
                    report(&dir, &app.name, &format!("{error:#}"));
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
        // One mistake a line.
        for mistake in error.lines() {
            report(&dir, name, mistake);
        }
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

fn report(dir: &Path, app: &str, mistake: &str) {
    println!("FAIL {app}: {mistake}");
    annotate("error", dir, &format!("apps/{app}/automata.yml"), mistake);
}

/// Resolve the app's Compose project the way a deployment would, and return what looks forgotten.
async fn check_app(ctx: &Ctx, app: &App, decrypt: bool) -> Result<Vec<String>> {
    let mut app = app.clone();
    if !decrypt {
        // Compose only needs each variable to be set.
        for key in std::mem::take(&mut app.env.encrypted).into_keys() {
            app.env.plain.insert(key, "placeholder".into());
        }
    }
    let target = reconcile::target(ctx, &app, None).await.context("reading the source repo")?;
    let dir = ctx.builds(&app.name).join("check");
    let release = deploy::prepare(ctx, &app, &target, &dir, !decrypt).await?;
    let mut warnings: Vec<String> = Vec::new();
    // Automata writes the Compose file of these apps, and passes everything on.
    if release.compose.extension().is_none_or(|kind| kind != "json") {
        let context = release.compose.parent().unwrap_or(&dir);
        warnings.extend(
            deploy::unused(&app, context)
                .into_iter()
                .map(|key| format!("env.{key} is set but no Compose file mentions it")),
        );
    }
    if app.backup.is_none() && !app.backup_declined {
        let config = deploy::compose(&app.name, &release, &["config", "--volumes"])?;
        let volumes = docker::output(config).await.unwrap_or_default();
        let volumes: Vec<_> = volumes.lines().filter(|line| !line.is_empty()).collect();
        if !volumes.is_empty() && app.image.is_none() | !app.volumes.is_empty() {
            let names = volumes.join(", ");
            warnings.push(format!("no backup of {names}; write backup: true, or backup: false if it needs none"));
        }
    }
    Ok(warnings)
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
    let text = std::fs::read_to_string(&full).unwrap_or_default();
    println!("{}", annotation(level, &file, message, &text));
}

fn annotation(level: &str, file: &str, message: &str, text: &str) -> String {
    let line = message
        .split_once(" at line ")
        .and_then(|(_, rest)| rest.split(|c: char| !c.is_ascii_digit()).next())
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .or_else(|| mentioned(text, message).map(|line| line.to_string()))
        .map(|line| format!(",line={line}"))
        .unwrap_or_default();
    let message = message.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A");
    format!("::{level} file={file}{line}::{message}")
}

/// The line whose key the message is about: the longest key that it mentions, such as a hostname.
fn mentioned(text: &str, message: &str) -> Option<usize> {
    let words: Vec<&str> = message
        .split(|c: char| !(c.is_alphanumeric() || "-_.*".contains(c)))
        .map(|w| w.trim_end_matches('.'))
        .collect();
    let keys = text.lines().enumerate().filter_map(|(index, line)| {
        let key = line.split_once(':')?.0.trim().trim_matches(['"', '\'', '-', ' ']);
        // `env.KEY` and `jobs.name` name the key after a dot.
        let found = !key.is_empty()
            && words.iter().any(|w| *w == key || w.strip_suffix(key).is_some_and(|rest| rest.ends_with('.')));
        found.then_some((key.len(), index + 1))
    });
    keys.max_by_key(|(length, line)| (*length, std::cmp::Reverse(*line))).map(|(_, line)| line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotations_point_at_the_line() {
        assert_eq!(
            annotation("error", "apps/web/automata.yml", "unknown field `x` at line 3 column 1\n50%", ""),
            "::error file=apps/web/automata.yml,line=3::unknown field `x` at line 3 column 1%0A50%25"
        );
        assert_eq!(annotation("warning", "a", "no position", "x: 1"), "::warning file=a::no position");
        let text = "image: a\nroutes:\n  \"*.example.com\": 80\n  w.example.com: 80\nenv:\n  API_KEY: x\n";
        for (message, line) in [
            ("route w.example.com: needs a service", Some(4)),
            ("route *.example.com: needs a service", Some(3)),
            ("env.API_KEY is set but no Compose file mentions it", Some(6)),
            ("no compose.yaml found", None),
        ] {
            assert_eq!(mentioned(text, message), line, "{message}");
        }
    }
}
