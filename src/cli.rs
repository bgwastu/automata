//! Commands for the person, or agent, on the host: everything the dashboard only shows.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use serde_json::Value;

use crate::secrets;

pub const USAGE: &str = "usage: automata [command]

Without a command, run the service.

On any machine:
  init <dir>                    start a new infra repo
  check [dir|owner/repo]        validate an infra repo before pushing it
  encrypt < secret-file         encrypt a value for encrypted_env
  reencrypt [dir]               rewrite costly encrypted values with the cheaper cost
  schema root|app               print a config schema

On the server, with sudo:
  status                        apps and anything that needs attention
  sync                          pull the infra repo now and retry failed deploys
  logs <app>                    follow the app's container logs
  deployments <app>             deployment history, with rollback ids
  rollback <app> <deployment>   run a retained deployment and hold automatic deploys
  resume <app>                  resume automatic deploys
  restart <app>                 restart the app
  backup <app>                  back up the app now
  snapshots <app>               list backups
  test-restore <app> <snapshot> check a backup in a disposable volume
  restore <app> <snapshot>      replace the app's volumes with a backup
  jobs <app>                    scheduled jobs and recent runs
  run <app> <job>               run a job now
  cancel <app> <run>            cancel a job run
  notify-test                   send a test alert
  update                        install the newest release
  --version";

/// Talks to the running service over its root-only socket.
struct Operator {
    http: reqwest::Client,
}

pub fn data_dir() -> PathBuf {
    std::env::var("DATA_DIR").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "/var/lib/automata".into()).into()
}

impl Operator {
    fn connect() -> Result<Self> {
        let socket = data_dir().join("operator.sock");
        std::os::unix::net::UnixStream::connect(&socket).with_context(|| {
            format!("cannot reach Automata at {}; is the service running, and are you using sudo?", socket.display())
        })?;
        Ok(Self { http: reqwest::Client::builder().unix_socket(socket).build()? })
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().await.unwrap_or_default();
        bail!("{}", if body.is_empty() { status.to_string() } else { body })
    }

    async fn get(&self, path: &str) -> Result<Value> {
        Ok(self.send(self.http.get(format!("http://automata{path}"))).await?.json().await?)
    }

    async fn text(&self, path: &str) -> Result<String> {
        Ok(self.send(self.http.get(format!("http://automata{path}"))).await?.text().await?)
    }

    /// Start an action, wait for it, and print its output.
    async fn act(&self, path: &str) -> Result<()> {
        let accepted: Value = self.send(self.http.post(format!("http://automata{path}"))).await?.json().await?;
        let id = accepted["operation_id"].as_i64().context("the service did not return an operation")?;
        let status = loop {
            let operation = self.get(&format!("/api/operations/{id}")).await?;
            match operation["status"].as_str() {
                Some("queued" | "running" | "cancelling") => tokio::time::sleep(Duration::from_secs(1)).await,
                status => break status.unwrap_or("unknown").to_string(),
            }
        };
        let logs = self.text(&format!("/api/operations/{id}/logs")).await?;
        if !logs.is_empty() {
            println!("{}", logs.trim_end());
        }
        match status.as_str() {
            "succeeded" | "cancelled" => Ok(()),
            status => bail!("{status}"),
        }
    }

    /// Print server-sent log lines until the stream ends or the user interrupts.
    async fn follow(&self, path: &str) -> Result<()> {
        let mut response = self.send(self.http.get(format!("http://automata{path}"))).await?;
        let mut buffer = Vec::new();
        let mut event = String::new();
        let mut out = std::io::stdout();
        while let Some(chunk) = response.chunk().await? {
            buffer.extend_from_slice(&chunk);
            while let Some(end) = buffer.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim_end_matches(['\n', '\r']);
                if line.is_empty() {
                    event.clear();
                } else if let Some(name) = line.strip_prefix("event: ") {
                    event = name.into();
                } else if let Some(data) = line.strip_prefix("data: ") {
                    match event.as_str() {
                        "end" => return Ok(()),
                        "log-error" => bail!("{data}"),
                        _ => writeln!(out, "{data}")?,
                    }
                }
            }
        }
        Ok(())
    }
}

/// Run an operator command. `args` starts with the command name.
pub async fn operate(args: &[String]) -> Result<()> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // These end up in request paths.
    if args
        .iter()
        .skip(1)
        .any(|a| a.is_empty() || !a.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b)))
    {
        bail!("{USAGE}");
    }
    let operator = Operator::connect()?;
    match args[..] {
        ["status"] => print_status(&operator.get("/api/state").await?),
        ["sync"] => operator.act("/api/sync").await?,
        ["logs", app] => operator.follow(&format!("/api/apps/{app}/logs")).await?,
        ["deployments", app] => {
            for d in operator.get(&format!("/api/apps/{app}/deployments")).await?.as_array().into_iter().flatten() {
                let state = if d["active"] == true {
                    "running"
                } else if !d["error"].is_null() {
                    "failed"
                } else if d["can_rollback"] == true {
                    "can roll back"
                } else {
                    ""
                };
                let subject = d["git"]["subject"].as_str().or_else(|| d["infra_git"]["subject"].as_str());
                println!(
                    "{}  {}  {}  {state}  {}",
                    text(d, "id"),
                    local(&d["at"]),
                    text(d, "rev"),
                    subject.unwrap_or("")
                );
            }
        }
        ["rollback", app, id] => operator.act(&format!("/api/apps/{app}/rollback?deployment={id}")).await?,
        ["resume", app] => operator.act(&format!("/api/apps/{app}/resume")).await?,
        ["restart", app] => operator.act(&format!("/api/apps/{app}/restart")).await?,
        ["backup", app] => operator.act(&format!("/api/apps/{app}/backup")).await?,
        ["snapshots", app] => {
            for s in operator.get(&format!("/api/apps/{app}/snapshots")).await?.as_array().into_iter().flatten() {
                println!("{}  {} MB", text(s, "id"), s["size"].as_u64().unwrap_or(0) / 1_000_000);
            }
        }
        ["test-restore", app, id] => operator.act(&format!("/api/apps/{app}/test-restore?snapshot={id}")).await?,
        ["restore", app, id] => operator.act(&format!("/api/apps/{app}/restore?snapshot={id}")).await?,
        ["jobs", app] => {
            let data = operator.get(&format!("/api/apps/{app}/jobs")).await?;
            for job in data["jobs"].as_array().into_iter().flatten() {
                let paused = if job["paused"] == true { "  paused" } else { "" };
                println!("job {}  {}  {}{paused}", job["id"], text(job, "schedule"), text(job, "name"));
            }
            for run in data["runs"].as_array().into_iter().flatten() {
                println!("run {}  {}  {}", run["id"], text(run, "status"), text(run, "name"));
            }
        }
        ["run", app, id] => operator.act(&format!("/api/apps/{app}/jobs/{id}/run")).await?,
        ["cancel", app, id] => operator.act(&format!("/api/apps/{app}/job-runs/{id}/cancel")).await?,
        ["notify-test"] => {
            operator.send(operator.http.post("http://automata/api/notify/test")).await?;
            println!("sent");
        }
        _ => bail!("{USAGE}"),
    }
    Ok(())
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("-")
}

fn local(millis: &Value) -> String {
    millis
        .as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|at| at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".into())
}

fn print_status(state: &Value) {
    println!("automata {}", text(state, "version"));
    for app in state["apps"].as_array().into_iter().flatten() {
        let containers: Vec<_> = app["containers"].as_array().into_iter().flatten().collect();
        let running = containers.iter().filter(|c| c["state"] == "running").count();
        let task = app["busy"].as_str().map(|task| format!("  {task}")).unwrap_or_default();
        let held = if app["rollback_hold"] == true { "  held after rollback" } else { "" };
        println!(
            "{:<24} {running}/{} running  {}{task}{held}",
            text(app, "name"),
            containers.len(),
            app["revision"].as_str().unwrap_or("not deployed"),
        );
    }
    let issues: Vec<_> = state["issues"].as_array().into_iter().flatten().collect();
    if issues.is_empty() {
        println!("\nNothing needs attention.");
        return;
    }
    println!("\nNeeds attention:");
    for issue in issues {
        println!("- {}: {}", text(issue, "title"), crate::alerts::summary(text(issue, "detail")));
    }
}

const SCHEMAS: &str = "https://raw.githubusercontent.com/bgwastu/automata/main/schemas";
/// Checks every push and pull request of an infra repo on GitHub.
const WORKFLOW: &str = "\
name: check
on: [push, pull_request]
jobs:
  automata:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: bgwastu/automata@main
";

/// Write a minimal infra repo with a password-protected dashboard and one app.
pub fn init(dir: &Path) -> Result<()> {
    let root = dir.join("automata.yml");
    if root.exists() {
        bail!("{} already exists", root.display());
    }
    let mut bytes = [0u8; 18];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| anyhow::anyhow!("could not generate a password"))?;
    let password = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let encrypted = secrets::encrypt(&password)?;
    std::fs::create_dir_all(dir.join("apps/whoami"))?;
    std::fs::create_dir_all(dir.join(".github/workflows"))?;
    std::fs::write(
        &root,
        format!("# yaml-language-server: $schema={SCHEMAS}/root.json\nenv:\n  DASHBOARD_PASSWORD: {encrypted}\n"),
    )?;
    std::fs::write(
        dir.join("apps/whoami/automata.yml"),
        format!("# yaml-language-server: $schema={SCHEMAS}/app.json\nimage: traefik/whoami:latest\n"),
    )?;
    std::fs::write(dir.join(".github/workflows/check.yml"), WORKFLOW)?;
    println!("Wrote {}, apps/whoami and a GitHub workflow that checks each push.", root.display());
    println!("Dashboard password: {password}");
    println!("Save it now. It is stored only as ciphertext.");
    Ok(())
}
